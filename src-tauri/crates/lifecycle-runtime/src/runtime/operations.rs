use super::*;

impl ReleaseARuntime {
    pub fn install<W>(
        &mut self,
        plan: ValidatedInstallPlan,
        identity: ExecutionIdentity,
        workspace: &mut W,
    ) -> LifecycleOutcome
    where
        W: LifecycleWorkspace,
        for<'guard> W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
    {
        if !identity.validate() {
            return rejected_invalid(None, plan.request().operation_id());
        }
        let acquired = match self.acquire(plan.request(), &identity) {
            Ok(outcome) => outcome,
            Err(outcome) => return outcome,
        };
        let (record, lease) = acquired;
        let prepared = match self.preflight_install(&plan, record.clone(), lease.clone(), workspace)
        {
            Ok(prepared) => prepared,
            Err(failure) => {
                let now_ms = self.store.now_ms();
                return self.finish_preflight_failure(record, lease, failure, now_ms);
            }
        };
        self.execute_prepared(prepared, &identity, workspace)
    }

    /// Explicit A2 update entry point. It uses the same validated file plan,
    /// journal, lease, and publication path as install, while rejecting an
    /// accidentally supplied install intent before lease acquisition.
    pub fn update<W>(
        &mut self,
        plan: ValidatedInstallPlan,
        identity: ExecutionIdentity,
        workspace: &mut W,
    ) -> LifecycleOutcome
    where
        W: LifecycleWorkspace,
        for<'guard> W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
    {
        if plan.request().intent().kind != LifecycleOperationKind::Update {
            return rejected_invalid(None, plan.request().operation_id());
        }
        self.install(plan, identity, workspace)
    }

    /// Executes a complete profile switch as one installation transaction.
    /// Child install/update identities remain plan bindings only: this method
    /// acquires exactly one outer `ProfileSwitch` lease and creates at most one
    /// filesystem journal for the whole batch.
    pub fn switch_profile<W>(
        &mut self,
        request: OperationRequest,
        plan: ProfileSwitchPlan,
        target: ProfileLockfile,
        resolved: Vec<ValidatedInstallPlan>,
        identity: ExecutionIdentity,
        workspace: &mut W,
    ) -> LifecycleOutcome
    where
        W: LifecycleWorkspace,
        for<'guard> W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
    {
        let request_matches = request.validate().is_ok()
            && request.intent().kind == LifecycleOperationKind::ProfileSwitch
            && request.intent().mod_instance_id.is_none()
            && request.intent().provider.is_none()
            && request.intent().archive_sha256.is_none()
            && request.intent().installation_id == plan.installation_id()
            && request.intent().profile_id.as_deref() == Some(plan.target_profile_id())
            && request
                .intent()
                .file_plan_fingerprint
                .as_deref()
                .is_some_and(|fingerprint| fingerprint.eq_ignore_ascii_case(plan.fingerprint()))
            && target.installation_id == plan.installation_id()
            && target.profile_id == plan.target_profile_id()
            && target.fingerprint().as_deref() == Ok(plan.target_lock_fingerprint());
        if !identity.validate() || !request_matches {
            return rejected_invalid(None, request.operation_id());
        }
        let acquired = match self.acquire(&request, &identity) {
            Ok(outcome) => outcome,
            Err(outcome) => return outcome,
        };
        let (record, lease) = acquired;
        let prepared = match self.preflight_profile_switch(
            &request,
            &plan,
            &target,
            &resolved,
            record.clone(),
            lease.clone(),
            workspace,
        ) {
            Ok(prepared) => prepared,
            Err(failure) => {
                let now_ms = self.store.now_ms();
                return self.finish_preflight_failure(record, lease, failure, now_ms);
            }
        };
        self.execute_prepared(prepared, &identity, workspace)
    }

    pub fn uninstall<W>(
        &mut self,
        plan: ValidatedUninstallPlan,
        identity: ExecutionIdentity,
        workspace: &mut W,
    ) -> LifecycleOutcome
    where
        W: LifecycleWorkspace,
        for<'guard> W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
    {
        if !identity.validate() {
            return rejected_invalid(None, plan.request().operation_id());
        }
        let acquired = match self.acquire(plan.request(), &identity) {
            Ok(outcome) => outcome,
            Err(outcome) => return outcome,
        };
        let (record, lease) = acquired;
        let prepared = match self.preflight_uninstall(
            plan.request(),
            record.clone(),
            lease.clone(),
            workspace,
        ) {
            Ok(prepared) => prepared,
            Err(failure) => {
                let now_ms = self.store.now_ms();
                return self.finish_preflight_failure(record, lease, failure, now_ms);
            }
        };
        self.execute_prepared(prepared, &identity, workspace)
    }

    pub fn repair<W>(
        &mut self,
        plan: ValidatedRepairPlan,
        identity: ExecutionIdentity,
        workspace: &mut W,
    ) -> LifecycleOutcome
    where
        W: LifecycleWorkspace,
        for<'guard> W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
    {
        if !identity.validate() || plan.request().intent().kind != LifecycleOperationKind::Repair {
            return rejected_invalid(None, plan.request().operation_id());
        }
        let acquired = match self.acquire(plan.request(), &identity) {
            Ok(outcome) => outcome,
            Err(outcome) => return outcome,
        };
        let (record, lease) = acquired;
        let prepared = match self.preflight_repair(&plan, record.clone(), lease.clone(), workspace)
        {
            Ok(prepared) => prepared,
            Err(failure) => {
                let now_ms = self.store.now_ms();
                return self.finish_preflight_failure(record, lease, failure, now_ms);
            }
        };
        self.execute_prepared(prepared, &identity, workspace)
    }

    pub fn restore_last_working_state<W>(
        &mut self,
        request: OperationRequest,
        identity: ExecutionIdentity,
        workspace: &mut W,
    ) -> LifecycleOutcome
    where
        W: LifecycleWorkspace,
        for<'guard> W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
    {
        if !identity.validate()
            || request.validate().is_err()
            || request.intent().kind != LifecycleOperationKind::Recover
        {
            return rejected_invalid(None, request.operation_id());
        }
        let acquired = match self.acquire(&request, &identity) {
            Ok(outcome) => outcome,
            Err(outcome) => return outcome,
        };
        let (record, lease) = acquired;
        let candidates = match self.store.restore_source_candidates(&record, &lease) {
            Ok(candidates) => candidates,
            Err(error) => {
                return self.recovery_required_from_store(record, None, error);
            }
        };
        let mut newest_failure = None;
        for generation in candidates {
            let prepared = match self.preflight_restore(
                request.clone(),
                record.clone(),
                lease.clone(),
                &generation,
                self.store.now_ms(),
                workspace,
            ) {
                Ok(prepared) => prepared,
                Err(failure) => {
                    if newest_failure.is_none() {
                        newest_failure = Some(failure);
                    }
                    continue;
                }
            };
            if let Err(error) = self
                .store
                .protect_restore_source(&record, &lease, &generation)
            {
                return self.recovery_required_from_store(record, None, error);
            }
            return self.execute_prepared(prepared, &identity, workspace);
        }
        let failure = newest_failure.unwrap_or_else(|| PreflightFailure {
            error: Box::new(product_error(
                ProductErrorCode::RecoveryUnavailable,
                "lifecycle.recovery_unavailable",
                Some(request.operation_id()),
                Some(OperationPhase::Preflight),
                false,
                RecoveryAction::NoAction,
            )),
            conflict: None,
            report: None,
        });
        let now_ms = self.store.now_ms();
        self.finish_preflight_failure(record, lease, failure, now_ms)
    }
}
