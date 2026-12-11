use super::*;

impl ReleaseARuntime {
    pub(super) fn execute_prepared<W>(
        &mut self,
        prepared: PreparedOperation,
        identity: &ExecutionIdentity,
        workspace: &mut W,
    ) -> LifecycleOutcome
    where
        W: LifecycleWorkspace,
        for<'guard> W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
    {
        let clock = self.store.clock();
        if prepared.mutations.is_empty() {
            let result_fingerprint = manifest_fingerprint(&prepared.target_manifest);
            let transaction_root = &prepared.transaction_root;
            let observations = &prepared.manifest_only_observations;
            let completed = if let Some(profile) = &prepared.profile_commit {
                if profile.exact_noop {
                    self.store.complete_profile_switch_noop(
                        &prepared.record,
                        &prepared.lease,
                        &result_fingerprint,
                        &profile.plan_fingerprint,
                        &profile.target,
                        || {
                            revalidate_manifest_only_claims::<W>(
                                workspace,
                                transaction_root,
                                observations,
                            )
                        },
                    )
                } else {
                    self.store.complete_profile_switch_manifest_only(
                        &prepared.record,
                        &prepared.lease,
                        &identity.recovery_generation_id,
                        &prepared.target_manifest,
                        &result_fingerprint,
                        &profile.plan_fingerprint,
                        profile.previous.as_ref(),
                        &profile.target,
                        || {
                            revalidate_manifest_only_claims::<W>(
                                workspace,
                                transaction_root,
                                observations,
                            )
                        },
                    )
                }
            } else {
                self.store.complete_manifest_only(
                    &prepared.record,
                    &prepared.lease,
                    &identity.recovery_generation_id,
                    &prepared.target_manifest,
                    &result_fingerprint,
                    || {
                        revalidate_manifest_only_claims::<W>(
                            workspace,
                            transaction_root,
                            observations,
                        )
                    },
                )
            };
            return match completed {
                Ok(operation) => LifecycleOutcome::Succeeded {
                    operation: Box::new(operation),
                    journal: None,
                    preflight: Box::new(prepared.preflight),
                },
                Err(error) => self.recovery_required_from_store(prepared.record, None, error),
            };
        }
        let roots = match workspace.prepare_workspace(
            prepared.request.operation_id(),
            &identity.recovery_generation_id,
            &prepared.transaction_root,
        ) {
            Ok(roots) if roots.validate() && roots.transaction == prepared.transaction_root => {
                roots
            }
            Ok(_) => {
                return self.recovery_required_from_filesystem(
                    prepared.record,
                    None,
                    FilesystemBoundaryError::RootIdentityChanged,
                )
            }
            Err(error) => {
                return self.recovery_required_from_filesystem(prepared.record, None, error)
            }
        };
        let recovery_chain_sha256 = hex_digest(
            format!(
                "{}\0{}\0{}",
                prepared.request.operation_id(),
                prepared.lease.lease_id,
                identity.recovery_generation_id
            )
            .as_bytes(),
        );
        let journal_started_at_ms = clock.now_ms();
        let journal = match LifecycleJournal::new(LifecycleJournalPayload {
            journal_sequence: 1,
            operation_id: prepared.request.operation_id().to_owned(),
            idempotency_key: prepared.request.idempotency_key().to_owned(),
            request_fingerprint: prepared.request.request_fingerprint().to_owned(),
            lease_id: prepared.lease.lease_id.clone(),
            operation_revision: prepared.record.revision,
            fencing_token: prepared.record.fencing_token,
            installation_id: prepared.request.intent().installation_id.clone(),
            operation: prepared.request.intent().kind,
            phase: OperationPhase::Preflight,
            transaction_root: roots.transaction.clone(),
            staging_root: roots.staging.clone(),
            backup_root: roots.backup.clone(),
            recovery_generation_id: identity.recovery_generation_id.clone(),
            recovery_chain_sha256,
            manifest_generation_before: prepared
                .previous_manifest
                .as_ref()
                .map_or(0, InstallationManifest::generation),
            manifest_generation_after: prepared.target_manifest.generation(),
            manifest_commit_state: ManifestCommitState::NotStarted,
            started_at_ms: journal_started_at_ms,
            updated_at_ms: journal_started_at_ms,
            mutations: prepared
                .mutations
                .iter()
                .map(|mutation| mutation.mutation.clone())
                .collect(),
            recovery_attempts: 0,
            pinned: false,
        }) {
            Ok(journal) => journal,
            Err(_) => {
                return rejected_invalid(Some(prepared.record), prepared.request.operation_id())
            }
        };
        let journal_created = if let Some(profile) = &prepared.profile_commit {
            self.store.create_profile_switch_journal(
                &prepared.record,
                &prepared.lease,
                &journal,
                prepared.previous_manifest.as_ref(),
                &prepared.target_manifest,
                &prepared.manifest_only_observations,
                &profile.plan_fingerprint,
                profile.previous.as_ref(),
                &profile.target,
            )
        } else {
            self.store.create_journal(
                &prepared.record,
                &prepared.lease,
                &journal,
                prepared.previous_manifest.as_ref(),
                &prepared.target_manifest,
                &prepared.manifest_only_observations,
                clock.now_ms(),
            )
        };
        if let Err(error) = journal_created {
            return self.recovery_required_from_store(prepared.record, None, error);
        }
        let rollback_on_failure = matches!(
            prepared.request.intent().kind,
            LifecycleOperationKind::Update
                | LifecycleOperationKind::Repair
                | LifecycleOperationKind::ProfileSwitch
        );
        let rollback_lease = prepared.lease.clone();
        let rollback_preflight = prepared.preflight.clone();
        match self.run_forward(prepared, identity, roots, journal, workspace) {
            Ok((operation, journal, preflight)) => LifecycleOutcome::Succeeded {
                operation: Box::new(operation),
                journal: Some(Box::new(journal)),
                preflight: Box::new(preflight),
            },
            Err(failure) => {
                let (record, journal, failure) = *failure;
                if rollback_on_failure {
                    if let Some(outcome) = self.try_immediate_failed_rollback(
                        &record,
                        &rollback_lease,
                        &journal,
                        &failure,
                        rollback_preflight,
                        workspace,
                    ) {
                        return outcome;
                    }
                }
                match failure {
                    ExecutionFailure::Store(error) => {
                        self.recovery_required_from_store(record, Some(journal), error)
                    }
                    ExecutionFailure::Filesystem(error) => {
                        self.recovery_required_from_filesystem(record, Some(journal), error)
                    }
                }
            }
        }
    }

    pub(super) fn try_immediate_failed_rollback<W>(
        &mut self,
        failed_record: &OperationRecord,
        lease: &OperationLease,
        failed_journal: &LifecycleJournal,
        failure: &ExecutionFailure,
        preflight: PreflightReport,
        workspace: &mut W,
    ) -> Option<LifecycleOutcome>
    where
        W: LifecycleWorkspace,
        for<'guard> W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
    {
        let ExecutionFailure::Filesystem(boundary_error) = failure else {
            return None;
        };
        let record = self
            .store
            .operation_by_id(failed_record.request.operation_id())
            .ok()
            .flatten()?;
        let journal = self
            .store
            .journal_by_operation(failed_journal.operation_id.as_str())
            .ok()
            .flatten()?;
        if record.state != OperationState::Running
            || journal.recovery_disposition() != JournalDisposition::RollBack
        {
            return None;
        }
        let code = filesystem_error_code(boundary_error);
        let (retryable, recovery_action) = match code {
            ProductErrorCode::ExternalModification | ProductErrorCode::PathEscapedRoot => {
                (false, RecoveryAction::ResolveConflict)
            }
            ProductErrorCode::LostOperationLease | ProductErrorCode::StaleOperationRevision => {
                return None
            }
            _ => (true, RecoveryAction::Retry),
        };
        let error = product_error(
            code,
            "lifecycle.mutation_rolled_back",
            Some(record.request.operation_id()),
            Some(record.phase),
            retryable,
            recovery_action,
        );
        let (rollback_record, rollback_journal) = self
            .store
            .begin_failed_rollback(&record, lease, &journal, error.clone())
            .ok()?;
        let terminalization = Terminalization {
            state: OperationState::Failed,
            error: Some(error.clone()),
            result_fingerprint: None,
            now_ms: self.store.now_ms(),
        };
        let (operation, _journal) = self
            .resume_recovery(
                rollback_record,
                lease.clone(),
                rollback_journal,
                JournalDisposition::RollBack,
                terminalization,
                workspace,
            )
            .ok()?;
        Some(LifecycleOutcome::Rejected {
            operation: Some(Box::new(operation)),
            error: Box::new(error),
            conflict: None,
            preflight: Some(Box::new(preflight)),
        })
    }

    pub(super) fn run_forward<W>(
        &mut self,
        prepared: PreparedOperation,
        identity: &ExecutionIdentity,
        roots: WorkspaceRoots,
        mut journal: LifecycleJournal,
        workspace: &mut W,
    ) -> ForwardResult
    where
        W: LifecycleWorkspace,
        for<'guard> W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
    {
        let clock = self.store.clock();
        let mut record = prepared.record;
        macro_rules! attempt {
            ($expression:expr) => {
                match $expression {
                    Ok(value) => value,
                    Err(error) => return Err(Box::new((record, journal, error.into()))),
                }
            };
        }
        (record, journal) = attempt!(self.store.transition_phase(
            &record,
            &prepared.lease,
            &journal,
            OperationPhase::Staging,
            clock.now_ms(),
        ));
        for prepared_mutation in &prepared.mutations {
            if prepared_mutation.mutation.action == MutationAction::Delete {
                continue;
            }
            let index = prepared_mutation.mutation.index as usize;
            let staging_path = attempt!(prepared_mutation
                .mutation
                .staging_path
                .as_ref()
                .ok_or(StoreError::InvalidTransition));
            let expected = attempt!(prepared_mutation
                .mutation
                .expected_sha256
                .as_deref()
                .ok_or(StoreError::InvalidTransition));
            let source = attempt!(prepared_mutation
                .source
                .as_ref()
                .ok_or(StoreError::InvalidTransition));
            attempt!(self.store.check_fault(FaultPoint::BeforeStagingEffect {
                index: prepared_mutation.mutation.index,
            }));
            let staged =
                attempt!(workspace.stage_file(&roots.staging, staging_path, source, expected,));
            attempt!(validate_regular_snapshot(
                &staged,
                &roots.staging,
                staging_path,
                None,
                expected,
            ));
            let mut payload = journal.clone().into_payload();
            payload.journal_sequence += 1;
            payload.mutations[index].checkpoint = MutationCheckpoint::Staged;
            payload.mutations[index].staging_sha256 = Some(expected.to_owned());
            let next = attempt!(LifecycleJournal::new(payload).map_err(StoreError::from));
            attempt!(self.store.checkpoint_mutation(
                &record,
                &prepared.lease,
                &journal,
                &next,
                index,
                clock.now_ms(),
            ));
            journal = next;
        }
        (record, journal) = attempt!(self.store.transition_phase(
            &record,
            &prepared.lease,
            &journal,
            OperationPhase::BackingUp,
            clock.now_ms(),
        ));
        for prepared_mutation in &prepared.mutations {
            if prepared_mutation.mutation.action == MutationAction::Create {
                continue;
            }
            let index = prepared_mutation.mutation.index as usize;
            let backup_path = attempt!(prepared_mutation
                .mutation
                .backup_path
                .as_ref()
                .ok_or(StoreError::InvalidTransition));
            let expected = attempt!(prepared_mutation
                .mutation
                .previous_sha256
                .as_deref()
                .ok_or(StoreError::InvalidTransition));
            attempt!(self.store.check_fault(FaultPoint::BeforeBackupEffect {
                index: prepared_mutation.mutation.index,
            }));
            let backup = attempt!(workspace.backup_file(
                &roots.transaction,
                &prepared_mutation.mutation.path,
                &roots.backup,
                backup_path,
                expected,
            ));
            attempt!(validate_regular_snapshot(
                &backup,
                &roots.backup,
                backup_path,
                None,
                expected,
            ));
            let mut payload = journal.clone().into_payload();
            payload.journal_sequence += 1;
            payload.mutations[index].checkpoint = MutationCheckpoint::BackupVerified;
            payload.mutations[index].backup_sha256 = Some(expected.to_owned());
            let next = attempt!(LifecycleJournal::new(payload).map_err(StoreError::from));
            attempt!(self.store.checkpoint_mutation(
                &record,
                &prepared.lease,
                &journal,
                &next,
                index,
                clock.now_ms(),
            ));
            journal = next;
        }
        (record, journal) = attempt!(self.store.transition_phase(
            &record,
            &prepared.lease,
            &journal,
            OperationPhase::Applying,
            clock.now_ms(),
        ));
        for index in 0..journal.mutations.len() {
            let next = attempt!(journal_with_checkpoint(
                &journal,
                index,
                MutationCheckpoint::Applied,
                clock.now_ms(),
            ));
            let effect = match journal.mutations[index].action {
                MutationAction::Create | MutationAction::Replace => MutationSideEffect::Publish,
                MutationAction::Delete => MutationSideEffect::Remove,
            };
            attempt!(self.store.check_fault(FaultPoint::BeforeFilesystemEffect {
                index: journal.mutations[index].index,
                effect,
            }));
            let transition = attempt!(ValidatedMutationTransition::new(
                &journal,
                &next,
                &record,
                &prepared.lease,
                clock.now_ms(),
                index,
                effect,
            )
            .map_err(StoreError::from));
            let receipt = attempt!(apply_forward_effect(
                &mut self.store,
                workspace,
                &prepared.lease,
                &record,
                &journal,
                &transition,
                clock.now_ms(),
            ));
            attempt!(validate_receipt(&receipt, &next, index));
            journal = next;
        }
        (record, journal) = attempt!(self.store.transition_phase(
            &record,
            &prepared.lease,
            &journal,
            OperationPhase::Verifying,
            clock.now_ms(),
        ));
        for index in 0..journal.mutations.len() {
            let mutation = &journal.mutations[index];
            let observation = attempt!(
                workspace.observe_preflight_no_follow(&roots.transaction, &mutation.path,)
            );
            attempt!(validate_output_observation(
                mutation,
                &roots.transaction,
                &observation,
            ));
            let next = attempt!(journal_with_checkpoint(
                &journal,
                index,
                MutationCheckpoint::OutputVerified,
                clock.now_ms(),
            ));
            attempt!(self.store.checkpoint_mutation(
                &record,
                &prepared.lease,
                &journal,
                &next,
                index,
                clock.now_ms(),
            ));
            journal = next;
        }
        (record, journal) = attempt!(self.store.transition_phase(
            &record,
            &prepared.lease,
            &journal,
            OperationPhase::Committing,
            clock.now_ms(),
        ));
        attempt!(revalidate_publication_claims::<W>(
            workspace,
            &journal,
            &prepared.manifest_only_observations,
        ));
        journal = attempt!(self.store.write_manifest_temporary(
            &record,
            &prepared.lease,
            &journal,
            clock.now_ms(),
        ));
        attempt!(revalidate_publication_claims::<W>(
            workspace,
            &journal,
            &prepared.manifest_only_observations,
        ));
        let publication_journal = journal.clone();
        let publication_observations = &prepared.manifest_only_observations;
        journal = attempt!(self.store.publish_manifest(
            &record,
            &prepared.lease,
            &journal,
            clock.now_ms(),
            || {
                revalidate_publication_claims::<W>(
                    workspace,
                    &publication_journal,
                    publication_observations,
                )
            },
        ));
        (record, journal) = attempt!(self.store.transition_phase(
            &record,
            &prepared.lease,
            &journal,
            OperationPhase::CleaningUp,
            clock.now_ms(),
        ));
        attempt!(self.store.check_fault(FaultPoint::BeforeCleanup));
        attempt!(self.store.assert_lease_current(&record, &prepared.lease));
        attempt!(workspace.cleanup_workspace(
            &roots,
            prepared.request.operation_id(),
            &identity.recovery_generation_id,
            true,
        ));
        attempt!(self.store.assert_lease_current(&record, &prepared.lease));
        attempt!(self.store.check_fault(FaultPoint::AfterCleanup));
        attempt!(self.store.assert_lease_current(&record, &prepared.lease));
        let result_fingerprint = manifest_fingerprint(&prepared.target_manifest);
        let (terminal_record, terminal_journal) = attempt!(self.store.terminalize(
            &record,
            &prepared.lease,
            &journal,
            Terminalization {
                state: OperationState::Succeeded,
                error: None,
                result_fingerprint: Some(result_fingerprint),
                now_ms: clock.now_ms(),
            },
        ));
        Ok((terminal_record, terminal_journal, prepared.preflight))
    }

    pub(super) fn finish_preflight_failure(
        &mut self,
        record: OperationRecord,
        lease: OperationLease,
        failure: PreflightFailure,
        now_ms: u64,
    ) -> LifecycleOutcome {
        match self
            .store
            .fail_without_journal(&record, &lease, (*failure.error).clone(), now_ms)
        {
            Ok(operation) => LifecycleOutcome::Rejected {
                operation: Some(Box::new(operation)),
                error: failure.error,
                conflict: failure.conflict,
                preflight: failure.report,
            },
            Err(error) => self.recovery_required_from_store(record, None, error),
        }
    }

    pub(super) fn recovery_required_from_store(
        &self,
        operation: OperationRecord,
        journal: Option<LifecycleJournal>,
        error: StoreError,
    ) -> LifecycleOutcome {
        let operation = self
            .store
            .operation_by_id(operation.request.operation_id())
            .ok()
            .flatten()
            .unwrap_or(operation);
        if operation.state.terminal() {
            return LifecycleOutcome::Existing {
                operation: Box::new(operation),
            };
        }
        let journal = self
            .store
            .journal_by_operation(operation.request.operation_id())
            .ok()
            .flatten()
            .or(journal);
        LifecycleOutcome::RecoveryRequired {
            error: Box::new(product_error(
                store_error_code(&error),
                "lifecycle.recovery_required",
                Some(operation.request.operation_id()),
                Some(operation.phase),
                true,
                RecoveryAction::Recover,
            )),
            operation: Box::new(operation),
            journal: journal.map(Box::new),
        }
    }

    pub(super) fn recovery_required_from_filesystem(
        &self,
        operation: OperationRecord,
        journal: Option<LifecycleJournal>,
        error: FilesystemBoundaryError,
    ) -> LifecycleOutcome {
        let operation = self
            .store
            .operation_by_id(operation.request.operation_id())
            .ok()
            .flatten()
            .unwrap_or(operation);
        if operation.state.terminal() {
            return LifecycleOutcome::Existing {
                operation: Box::new(operation),
            };
        }
        let journal = self
            .store
            .journal_by_operation(operation.request.operation_id())
            .ok()
            .flatten()
            .or(journal);
        LifecycleOutcome::RecoveryRequired {
            error: Box::new(product_error(
                filesystem_error_code(&error),
                "lifecycle.recovery_required",
                Some(operation.request.operation_id()),
                Some(operation.phase),
                true,
                RecoveryAction::Recover,
            )),
            operation: Box::new(operation),
            journal: journal.map(Box::new),
        }
    }

    pub fn recover_startup<W, F>(
        &mut self,
        owner_instance_id: &str,
        now_ms: u64,
        lease_ttl_ms: u64,
        next_lease_id: F,
        workspace: &mut W,
    ) -> Vec<StartupRecoveryOutcome>
    where
        W: LifecycleWorkspace,
        for<'guard> W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
        F: FnMut(&OperationRecord) -> String,
    {
        self.recover_startup_scoped(
            owner_instance_id,
            None,
            now_ms,
            lease_ttl_ms,
            next_lease_id,
            workspace,
        )
    }

    pub fn recover_startup_installation<W, F>(
        &mut self,
        owner_instance_id: &str,
        installation_id: &str,
        now_ms: u64,
        lease_ttl_ms: u64,
        next_lease_id: F,
        workspace: &mut W,
    ) -> Vec<StartupRecoveryOutcome>
    where
        W: LifecycleWorkspace,
        for<'guard> W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
        F: FnMut(&OperationRecord) -> String,
    {
        self.recover_startup_scoped(
            owner_instance_id,
            Some(installation_id),
            now_ms,
            lease_ttl_ms,
            next_lease_id,
            workspace,
        )
    }

    pub(super) fn recover_startup_scoped<W, F>(
        &mut self,
        owner_instance_id: &str,
        installation_id: Option<&str>,
        _now_ms: u64,
        lease_ttl_ms: u64,
        mut next_lease_id: F,
        workspace: &mut W,
    ) -> Vec<StartupRecoveryOutcome>
    where
        W: LifecycleWorkspace,
        for<'guard> W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
        F: FnMut(&OperationRecord) -> String,
    {
        let clock = self.store.clock();
        let interrupted = match self.store.interrupted_operations() {
            Ok(interrupted) => interrupted,
            Err(_) => {
                return vec![StartupRecoveryOutcome::StoreBlocked {
                    error: Box::new(product_error(
                        ProductErrorCode::RecoveryUnavailable,
                        "lifecycle.recovery_unavailable",
                        None,
                        None,
                        false,
                        RecoveryAction::NoAction,
                    )),
                }]
            }
        };
        let mut outcomes = Vec::with_capacity(interrupted.len());
        for interrupted in interrupted {
            if installation_id.is_some_and(|installation_id| {
                interrupted.record.request.intent().installation_id != installation_id
            }) {
                continue;
            }
            if interrupted.lease.active_at(clock.now_ms()) {
                outcomes.push(StartupRecoveryOutcome::Active {
                    operation: Box::new(interrupted.record),
                    expires_at_ms: interrupted.lease.expires_at_ms,
                });
                continue;
            }
            let Some(stalled_journal) = interrupted.journal else {
                match self
                    .store
                    .recover_abandoned_preflight(&interrupted, clock.now_ms())
                {
                    Ok(operation) => outcomes.push(StartupRecoveryOutcome::Recovered {
                        operation: Box::new(operation),
                        journal: None,
                        disposition: JournalDisposition::RollBack,
                    }),
                    Err(_) => outcomes.push(StartupRecoveryOutcome::Blocked {
                        operation: Box::new(interrupted.record),
                        journal: None,
                        error: Box::new(product_error(
                            ProductErrorCode::RecoveryUnavailable,
                            "lifecycle.recovery_unavailable",
                            Some(interrupted.lease.operation_id.as_str()),
                            Some(OperationPhase::Preflight),
                            false,
                            RecoveryAction::NoAction,
                        )),
                    }),
                }
                continue;
            };
            let disposition = stalled_journal.recovery_disposition();
            let lease_id = next_lease_id(&interrupted.record);
            let now_ms = clock.now_ms();
            let Some(expires_at_ms) = now_ms.checked_add(lease_ttl_ms) else {
                outcomes.push(recovery_blocked(
                    interrupted.record,
                    Some(stalled_journal),
                    ProductErrorCode::InvalidRequest,
                ));
                continue;
            };
            let recovery_lease = OperationLease {
                installation_id: interrupted.lease.installation_id.clone(),
                operation_id: interrupted.lease.operation_id.clone(),
                lease_id,
                owner_instance_id: owner_instance_id.to_owned(),
                fencing_token: interrupted.lease.fencing_token,
                acquired_at_ms: now_ms,
                expires_at_ms,
            };
            let recovery_phase = if stalled_journal.phase == OperationPhase::CleaningUp {
                OperationPhase::CleaningUp
            } else if disposition == JournalDisposition::FinalizeVerifiedCommit {
                OperationPhase::Committing
            } else {
                OperationPhase::RollingBack
            };
            let mut record_payload = interrupted.record.clone().into_payload();
            record_payload.state = OperationState::RecoveryRequired;
            record_payload.phase = recovery_phase;
            record_payload.updated_at_ms = now_ms.max(interrupted.record.updated_at_ms);
            record_payload.result_fingerprint = None;
            record_payload.error = Some(product_error(
                ProductErrorCode::RecoveryRequired,
                "lifecycle.recovery_required",
                Some(interrupted.record.request.operation_id()),
                Some(recovery_phase),
                true,
                RecoveryAction::Recover,
            ));
            let recovery_record = match OperationRecord::new(record_payload) {
                Ok(record) => record,
                Err(_) => {
                    outcomes.push(recovery_blocked(
                        interrupted.record,
                        Some(stalled_journal),
                        ProductErrorCode::RecoveryUnavailable,
                    ));
                    continue;
                }
            };
            let mut journal_payload = stalled_journal.clone().into_payload();
            journal_payload.lease_id = recovery_lease.lease_id.clone();
            journal_payload.recovery_chain_sha256 =
                match stalled_journal.next_recovery_chain_sha256(&recovery_lease.lease_id) {
                    Ok(hash) => hash,
                    Err(_) => {
                        outcomes.push(recovery_blocked(
                            interrupted.record,
                            Some(stalled_journal),
                            ProductErrorCode::RecoveryUnavailable,
                        ));
                        continue;
                    }
                };
            journal_payload.phase = recovery_phase;
            journal_payload.updated_at_ms = now_ms.max(stalled_journal.updated_at_ms);
            journal_payload.recovery_attempts = stalled_journal.recovery_attempts.saturating_add(1);
            let recovery_journal = match LifecycleJournal::new(journal_payload) {
                Ok(journal) => journal,
                Err(_) => {
                    outcomes.push(recovery_blocked(
                        interrupted.record,
                        Some(stalled_journal),
                        ProductErrorCode::RecoveryUnavailable,
                    ));
                    continue;
                }
            };
            let rebind = match ValidatedRecoveryRebind::new(
                &stalled_journal,
                &interrupted.record,
                &recovery_journal,
                &recovery_record,
                &recovery_lease,
                clock.now_ms(),
            ) {
                Ok(rebind) => rebind,
                Err(_) => {
                    outcomes.push(recovery_blocked(
                        interrupted.record,
                        Some(stalled_journal),
                        ProductErrorCode::RecoveryUnavailable,
                    ));
                    continue;
                }
            };
            match self.store.rebind_and_lock_recovery(&rebind, clock.now_ms()) {
                Ok(guard) => drop(guard),
                Err(_) => {
                    outcomes.push(recovery_blocked(
                        interrupted.record,
                        Some(stalled_journal),
                        ProductErrorCode::RecoveryUnavailable,
                    ));
                    continue;
                }
            }
            let terminalization = Terminalization {
                state: OperationState::Recovered,
                error: None,
                result_fingerprint: None,
                now_ms: clock.now_ms(),
            };
            outcomes.push(
                match self.resume_recovery(
                    recovery_record,
                    recovery_lease,
                    recovery_journal,
                    disposition,
                    terminalization,
                    workspace,
                ) {
                    Ok((operation, journal)) => StartupRecoveryOutcome::Recovered {
                        operation: Box::new(operation),
                        journal: Some(Box::new(journal)),
                        disposition,
                    },
                    Err(failure) => {
                        let (operation, journal, code) = *failure;
                        recovery_blocked(operation, Some(journal), code)
                    }
                },
            );
        }
        outcomes
    }

    pub(super) fn resume_recovery<W>(
        &mut self,
        mut record: OperationRecord,
        lease: OperationLease,
        mut journal: LifecycleJournal,
        _disposition: JournalDisposition,
        mut terminalization: Terminalization,
        workspace: &mut W,
    ) -> RecoveryResumeResult
    where
        W: LifecycleWorkspace,
        for<'guard> W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
    {
        let clock = self.store.clock();
        let roots = WorkspaceRoots {
            transaction: journal.transaction_root.clone(),
            staging: journal.staging_root.clone(),
            backup: journal.backup_root.clone(),
        };
        let result = (|| -> Result<(OperationRecord, LifecycleJournal), ExecutionFailure> {
            let manifest_only_observations = self
                .store
                .generation_manifest_only_observations(&journal.recovery_generation_id)?;
            if journal.phase == OperationPhase::Committing {
                if journal.manifest_commit_state == ManifestCommitState::NotStarted {
                    revalidate_publication_claims::<W>(
                        workspace,
                        &journal,
                        &manifest_only_observations,
                    )?;
                    journal = self.store.write_manifest_temporary(
                        &record,
                        &lease,
                        &journal,
                        clock.now_ms(),
                    )?;
                }
                if journal.manifest_commit_state == ManifestCommitState::TemporaryWritten {
                    revalidate_publication_claims::<W>(
                        workspace,
                        &journal,
                        &manifest_only_observations,
                    )?;
                    let publication_journal = journal.clone();
                    journal = self.store.publish_manifest(
                        &record,
                        &lease,
                        &journal,
                        clock.now_ms(),
                        || {
                            revalidate_publication_claims::<W>(
                                workspace,
                                &publication_journal,
                                &manifest_only_observations,
                            )
                        },
                    )?;
                }
                (record, journal) = self.store.transition_phase(
                    &record,
                    &lease,
                    &journal,
                    OperationPhase::CleaningUp,
                    clock.now_ms(),
                )?;
            } else if journal.phase == OperationPhase::RollingBack {
                let mut rollback_order: Vec<_> = (0..journal.mutations.len()).collect();
                if journal.operation == LifecycleOperationKind::ProfileSwitch {
                    rollback_order.reverse();
                }
                for index in rollback_order {
                    journal = self.recover_mutation(
                        &record,
                        &lease,
                        &journal,
                        index,
                        clock.now_ms(),
                        workspace,
                    )?;
                }
                (record, journal) = self.store.transition_phase(
                    &record,
                    &lease,
                    &journal,
                    OperationPhase::CleaningUp,
                    clock.now_ms(),
                )?;
            }
            if journal.phase != OperationPhase::CleaningUp {
                return Err(StoreError::InvalidTransition.into());
            }
            let committed = journal.manifest_commit_state == ManifestCommitState::Published;
            self.store.check_fault(FaultPoint::BeforeCleanup)?;
            self.store.assert_lease_current(&record, &lease)?;
            workspace.cleanup_workspace(
                &roots,
                &journal.operation_id,
                &journal.recovery_generation_id,
                committed,
            )?;
            self.store.assert_lease_current(&record, &lease)?;
            self.store.check_fault(FaultPoint::AfterCleanup)?;
            self.store.assert_lease_current(&record, &lease)?;
            let result_fingerprint = committed
                .then(|| self.store.manifest(&journal.installation_id))
                .transpose()?
                .flatten()
                .map(|manifest| manifest_fingerprint(&manifest));
            terminalization.result_fingerprint = result_fingerprint;
            terminalization.now_ms = clock.now_ms();
            self.store
                .terminalize(&record, &lease, &journal, terminalization)
                .map_err(ExecutionFailure::from)
        })();
        result.map_err(|failure| {
            let code = match failure {
                ExecutionFailure::Store(error) => store_error_code(&error),
                ExecutionFailure::Filesystem(error) => filesystem_error_code(&error),
            };
            Box::new((record, journal, code))
        })
    }

    pub(super) fn recover_mutation<W>(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
        journal: &LifecycleJournal,
        index: usize,
        now_ms: u64,
        workspace: &mut W,
    ) -> Result<LifecycleJournal, ExecutionFailure>
    where
        W: LifecycleWorkspace,
        for<'guard> W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
    {
        let mutation = &journal.mutations[index];
        match mutation.checkpoint {
            MutationCheckpoint::NoEffect | MutationCheckpoint::RolledBack => Ok(journal.clone()),
            MutationCheckpoint::Planned => self.reconcile(
                record,
                lease,
                journal,
                index,
                ReconciliationScope::PreEffect,
                ReconciliationOutcome::EffectNotApplied,
                now_ms,
                workspace,
            ),
            MutationCheckpoint::Staged if mutation.action == MutationAction::Replace => self
                .reconcile(
                    record,
                    lease,
                    journal,
                    index,
                    ReconciliationScope::PreEffect,
                    ReconciliationOutcome::EffectNotApplied,
                    now_ms,
                    workspace,
                ),
            MutationCheckpoint::Staged | MutationCheckpoint::BackupVerified => {
                let observation = workspace
                    .observe_preflight_no_follow(&journal.transaction_root, &mutation.path)?;
                let outcome = forward_reconciliation_outcome(mutation, &observation)?;
                let reconciled = self.reconcile(
                    record,
                    lease,
                    journal,
                    index,
                    ReconciliationScope::ForwardMutation,
                    outcome,
                    now_ms,
                    workspace,
                )?;
                if outcome == ReconciliationOutcome::EffectApplied {
                    self.rollback_applied(record, lease, &reconciled, index, now_ms, workspace)
                } else {
                    Ok(reconciled)
                }
            }
            MutationCheckpoint::Applied | MutationCheckpoint::OutputVerified => {
                let observation = workspace
                    .observe_preflight_no_follow(&journal.transaction_root, &mutation.path)?;
                if rollback_effect_landed(mutation, &observation)? {
                    self.reconcile(
                        record,
                        lease,
                        journal,
                        index,
                        ReconciliationScope::Rollback,
                        ReconciliationOutcome::EffectApplied,
                        now_ms,
                        workspace,
                    )
                } else {
                    self.rollback_applied(record, lease, journal, index, now_ms, workspace)
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn reconcile<W>(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
        journal: &LifecycleJournal,
        index: usize,
        scope: ReconciliationScope,
        outcome: ReconciliationOutcome,
        now_ms: u64,
        workspace: &mut W,
    ) -> Result<LifecycleJournal, ExecutionFailure>
    where
        W: LifecycleWorkspace,
        for<'guard> W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
    {
        let checkpoint = match (scope, outcome) {
            (ReconciliationScope::ForwardMutation, ReconciliationOutcome::EffectApplied) => {
                MutationCheckpoint::Applied
            }
            (ReconciliationScope::PreEffect, _) => MutationCheckpoint::NoEffect,
            _ => MutationCheckpoint::RolledBack,
        };
        let next = journal_with_checkpoint(journal, index, checkpoint, now_ms)?;
        let reconciliation = ValidatedMutationReconciliation::new(
            journal,
            &next,
            record,
            lease,
            now_ms,
            ReconciliationDecision::new(index, scope, outcome),
        )?;
        let mut guard = self.store.lock_mutation(lease, record, journal, now_ms)?;
        let destination =
            <W as LifecycleFilesystemBoundary<DurableMutationGuard<'_>>>::observe_no_follow(
                workspace,
                &journal.transaction_root,
                &journal.mutations[index].path,
            )?;
        <W as LifecycleFilesystemBoundary<DurableMutationGuard<'_>>>::reconcile_uncertain_effect(
            workspace,
            &mut guard,
            now_ms,
            &destination,
            &reconciliation,
        )?;
        Ok(next)
    }

    pub(super) fn rollback_applied<W>(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
        journal: &LifecycleJournal,
        index: usize,
        now_ms: u64,
        workspace: &mut W,
    ) -> Result<LifecycleJournal, ExecutionFailure>
    where
        W: LifecycleWorkspace,
        for<'guard> W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
    {
        let mutation = &journal.mutations[index];
        let effect = if mutation.action == MutationAction::Create {
            MutationSideEffect::Remove
        } else {
            MutationSideEffect::RestoreBackup
        };
        self.store.check_fault(FaultPoint::BeforeFilesystemEffect {
            index: mutation.index,
            effect,
        })?;
        let next = journal_with_checkpoint(journal, index, MutationCheckpoint::RolledBack, now_ms)?;
        let transition =
            ValidatedMutationTransition::new(journal, &next, record, lease, now_ms, index, effect)?;
        let mut guard = self.store.lock_mutation(lease, record, journal, now_ms)?;
        let destination =
            <W as LifecycleFilesystemBoundary<DurableMutationGuard<'_>>>::observe_no_follow(
                workspace,
                &journal.transaction_root,
                &mutation.path,
            )?;
        if mutation.action == MutationAction::Create {
            <W as LifecycleFilesystemBoundary<DurableMutationGuard<'_>>>::remove_verified(
                workspace,
                &mut guard,
                now_ms,
                &destination,
                &transition,
            )?;
        } else {
            let backup_path = mutation
                .backup_path
                .as_ref()
                .ok_or(FilesystemBoundaryError::VerificationFailed)?;
            let backup =
                <W as LifecycleFilesystemBoundary<DurableMutationGuard<'_>>>::observe_no_follow(
                    workspace,
                    &journal.backup_root,
                    backup_path,
                )?;
            <W as LifecycleFilesystemBoundary<DurableMutationGuard<'_>>>::restore_verified_backup(
                workspace,
                &mut guard,
                now_ms,
                &backup,
                &destination,
                &transition,
            )?;
        }
        Ok(next)
    }
}
