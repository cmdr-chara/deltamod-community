use super::*;

impl<'guard> LifecycleFilesystemBoundary<DurableMutationGuard<'guard>> for OsLifecycleWorkspace {
    type Observation = OsObservation;

    fn root_identity(&self) -> Result<RootIdentity, FilesystemBoundaryError> {
        self.transaction_root_identity()
    }

    fn observe_no_follow(
        &self,
        expected_root: &RootIdentity,
        path: &ValidatedRelativePath,
    ) -> Result<Self::Observation, FilesystemBoundaryError> {
        let root = self.root_path(expected_root)?.to_owned();
        self.observe_at(&root, expected_root, path)
    }

    fn publish_verified(
        &mut self,
        guard: &mut DurableMutationGuard<'guard>,
        now_ms: u64,
        staged: &Self::Observation,
        destination: &Self::Observation,
        transition: &ValidatedMutationTransition,
    ) -> Result<PublicationReceipt, FilesystemBoundaryError> {
        guard.assert_current(now_ms).map_err(map_fence)?;
        self.ensure_current(staged)?;
        self.ensure_current(destination)?;
        let sha256 = transition.validate_publication(&staged.snapshot, &destination.snapshot)?;
        let prepared_destination = self.prepare_missing_destination_parent(destination)?;
        let destination = prepared_destination.as_ref().unwrap_or(destination);
        self.ensure_current(destination)?;
        transition.validate_publication(&staged.snapshot, &destination.snapshot)?;
        publication::publish_from_observation(
            staged,
            destination,
            transition.mutation().action == deltamod_product_contracts::MutationAction::Replace,
            &sha256,
        )?;
        let published = self.observe_at(
            &destination.root,
            &destination.snapshot.root_identity,
            &destination.snapshot.path,
        )?;
        if !matches!(&published.snapshot.state, ObservedFileState::Regular { sha256: actual, link_count: 1, .. } if actual.eq_ignore_ascii_case(&sha256))
        {
            return Err(FilesystemBoundaryError::VerificationFailed);
        }
        guard
            .checkpoint_after_side_effect(now_ms, transition)
            .map_err(map_fence)?;
        Ok(Self::receipt(guard, destination, Some(sha256)))
    }

    fn remove_verified(
        &mut self,
        guard: &mut DurableMutationGuard<'guard>,
        now_ms: u64,
        destination: &Self::Observation,
        transition: &ValidatedMutationTransition,
    ) -> Result<PublicationReceipt, FilesystemBoundaryError> {
        guard.assert_current(now_ms).map_err(map_fence)?;
        self.ensure_current(destination)?;
        transition.validate_removal(&destination.snapshot)?;
        publication::remove_observation(destination)?;
        guard
            .checkpoint_after_side_effect(now_ms, transition)
            .map_err(map_fence)?;
        Ok(Self::receipt(guard, destination, None))
    }

    fn restore_verified_backup(
        &mut self,
        guard: &mut DurableMutationGuard<'guard>,
        now_ms: u64,
        backup: &Self::Observation,
        destination: &Self::Observation,
        transition: &ValidatedMutationTransition,
    ) -> Result<PublicationReceipt, FilesystemBoundaryError> {
        guard.assert_current(now_ms).map_err(map_fence)?;
        self.ensure_current(backup)?;
        self.ensure_current(destination)?;
        let sha256 =
            transition.validate_backup_restoration(&backup.snapshot, &destination.snapshot)?;
        let prepared_destination = self.prepare_missing_destination_parent(destination)?;
        let destination = prepared_destination.as_ref().unwrap_or(destination);
        self.ensure_current(destination)?;
        transition.validate_backup_restoration(&backup.snapshot, &destination.snapshot)?;
        publication::publish_from_observation(
            backup,
            destination,
            transition.mutation().action == deltamod_product_contracts::MutationAction::Replace,
            &sha256,
        )?;
        guard
            .checkpoint_after_side_effect(now_ms, transition)
            .map_err(map_fence)?;
        Ok(Self::receipt(guard, destination, Some(sha256)))
    }

    fn reconcile_uncertain_effect(
        &mut self,
        guard: &mut DurableMutationGuard<'guard>,
        now_ms: u64,
        destination: &Self::Observation,
        reconciliation: &ValidatedMutationReconciliation,
    ) -> Result<PublicationReceipt, FilesystemBoundaryError> {
        guard.assert_current(now_ms).map_err(map_fence)?;
        self.ensure_current(destination)?;
        reconciliation.validate_destination_observation(&destination.snapshot)?;
        let sha256 = match &destination.snapshot.state {
            ObservedFileState::Regular { sha256, .. } => Some(sha256.clone()),
            _ => None,
        };
        guard
            .checkpoint_after_reconciliation(now_ms, reconciliation)
            .map_err(map_fence)?;
        Ok(Self::receipt(guard, destination, sha256))
    }
}
