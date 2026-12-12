use super::*;

impl ReleaseARuntime {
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
}
