use super::*;

/// Store/filesystem failure from the production crash-safe retention adapter.
#[cfg(any(unix, windows))]
#[derive(Debug, Error)]
pub enum CrashSafeRetentionError {
    #[error(transparent)]
    Store(#[from] crate::StoreError),
    #[error("recovery workspace retention failed: {0}")]
    Filesystem(deltamod_product_contracts::FilesystemBoundaryError),
}

#[cfg(any(unix, windows))]
impl From<deltamod_product_contracts::FilesystemBoundaryError> for CrashSafeRetentionError {
    fn from(error: deltamod_product_contracts::FilesystemBoundaryError) -> Self {
        Self::Filesystem(error)
    }
}

/// Result of reconciling durable deletion tombstones during startup.
#[cfg(any(unix, windows))]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecoveryRetentionReconciliation {
    pub finalized_generation_ids: Vec<String>,
}

/// Production adapter that coordinates the durable store with the exact
/// identity-pinned OS workspace. `reconcile_startup` is intentionally public so
/// shell integration can run it immediately after both roots are opened.
#[cfg(any(unix, windows))]
pub struct CrashSafeRetentionRuntime<'a> {
    store: &'a mut crate::DurableLifecycleStore,
    workspace: &'a mut crate::OsLifecycleWorkspace,
}

#[cfg(any(unix, windows))]
impl<'a> CrashSafeRetentionRuntime<'a> {
    #[must_use]
    pub fn new(
        store: &'a mut crate::DurableLifecycleStore,
        workspace: &'a mut crate::OsLifecycleWorkspace,
    ) -> Self {
        Self { store, workspace }
    }

    /// Finishes every prepared or purged deletion tombstone. Each phase is
    /// idempotent, so process termination between any two calls is safe.
    pub fn reconcile_startup(
        &mut self,
    ) -> Result<RecoveryRetentionReconciliation, CrashSafeRetentionError> {
        let pending = self.store.pending_recovery_deletions()?;
        let mut finalized_generation_ids = Vec::new();
        for tombstone in pending {
            let generation_id = tombstone.generation_id().to_owned();
            self.reconcile_one(tombstone)?;
            finalized_generation_ids.push(generation_id);
        }
        Ok(RecoveryRetentionReconciliation {
            finalized_generation_ids,
        })
    }

    /// Reconciles one tombstone after the shell has selected the workspace
    /// belonging to its installation. Stores shared by multiple installation
    /// roots must route each tombstone before calling this method.
    pub fn reconcile_deletion(
        &mut self,
        tombstone: PendingRecoveryDeletion,
    ) -> Result<(), CrashSafeRetentionError> {
        self.reconcile_one(tombstone)
    }

    /// Runs startup reconciliation, refreshes persisted storage measurements,
    /// plans retention, and executes generation deletion before operation
    /// history cleanup.
    pub fn enforce(
        &mut self,
        policy: RetentionPolicy,
        now_ms: u64,
    ) -> Result<RetentionRun, RetentionEnforcementError<CrashSafeRetentionError>> {
        enforce_retention(self, policy, now_ms)
    }

    fn synchronize_generation_storage(&mut self) -> Result<(), CrashSafeRetentionError> {
        for (generation_id, operation_id, _) in self.store.recovery_generation_storage_requests()? {
            let storage = self
                .workspace
                .recovery_generation_storage(&generation_id, &operation_id)?;
            self.store.bind_recovery_generation_storage(storage)?;
        }
        Ok(())
    }

    fn reconcile_one(
        &mut self,
        mut tombstone: PendingRecoveryDeletion,
    ) -> Result<(), CrashSafeRetentionError> {
        if tombstone.phase() == RecoveryDeletionPhase::Prepared {
            self.workspace.quarantine_recovery_generation(&tombstone)?;
            let receipt = self
                .workspace
                .purge_quarantined_recovery_generation(&tombstone)?;
            tombstone = self
                .store
                .mark_recovery_generation_purged(&tombstone, &receipt)?;
        }
        let receipt = self
            .workspace
            .remove_purged_recovery_quarantine(&tombstone)?;
        self.store
            .finalize_recovery_generation_deletion(&tombstone, &receipt)?;
        Ok(())
    }
}

#[cfg(any(unix, windows))]
impl RetentionBackend for CrashSafeRetentionRuntime<'_> {
    type Error = CrashSafeRetentionError;

    fn retention_snapshot(&mut self) -> Result<RetentionSnapshot, Self::Error> {
        self.reconcile_startup()?;
        self.synchronize_generation_storage()?;
        self.store.retention_snapshot().map_err(Into::into)
    }

    fn delete_recovery_generation(
        &mut self,
        expected: &RecoveryGenerationEntry,
    ) -> Result<(), Self::Error> {
        let storage_required = self
            .store
            .recovery_generation_storage_requests()?
            .iter()
            .any(|(generation_id, operation_id, _)| {
                generation_id == &expected.generation.generation_id
                    && operation_id == &expected.operation_id
            });
        if storage_required {
            let storage = self.workspace.recovery_generation_storage(
                &expected.generation.generation_id,
                &expected.operation_id,
            )?;
            self.store.bind_recovery_generation_storage(storage)?;
        }
        let tombstone = self.store.prepare_recovery_generation_deletion(expected)?;
        self.reconcile_one(tombstone)
    }

    fn delete_operation_history(
        &mut self,
        expected: &OperationHistoryEntry,
    ) -> Result<(), Self::Error> {
        self.store
            .delete_operation_history(expected)
            .map_err(Into::into)
    }
}
