use super::*;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ObservedFileState {
    Missing,
    Regular {
        sha256: String,
        file_id: String,
        link_count: u64,
    },
    NonRegular,
    Unreadable,
}

impl ObservedFileState {
    fn validate(&self) -> Result<(), SchemaError> {
        match self {
            Self::Regular {
                sha256,
                file_id,
                link_count,
            } if valid_sha256(sha256) && valid_id(file_id, 256) && *link_count > 0 => Ok(()),
            Self::Missing | Self::NonRegular | Self::Unreadable => Ok(()),
            Self::Regular { .. } => Err(SchemaError::InvalidDocument("file observation")),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ObservationSnapshot {
    pub root_identity: RootIdentity,
    pub path: ValidatedRelativePath,
    pub path_identity_key: String,
    pub state: ObservedFileState,
    pub observation_sequence: u64,
}

impl ObservationSnapshot {
    pub fn validate(&self) -> Result<(), SchemaError> {
        self.root_identity.validate()?;
        self.state.validate()?;
        if valid_identity_key(&self.path_identity_key) && self.observation_sequence > 0 {
            Ok(())
        } else {
            Err(SchemaError::InvalidDocument("observation snapshot"))
        }
    }
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum FilesystemBoundaryError {
    #[error("transaction root identity changed")]
    RootIdentityChanged,
    #[error("path component is a link, reparse point, or alias")]
    UnsafeAlias,
    #[error("observed entry changed before publication")]
    ObservationChanged,
    #[error("operation lease is no longer current")]
    LostLease,
    #[error("journal sequence changed before publication")]
    StaleJournal,
    #[error("published output did not match the expected hash")]
    VerificationFailed,
    #[error("filesystem operation failed")]
    Io,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MutationSideEffect {
    Publish,
    Remove,
    RestoreBackup,
}

/// A journal transition that authorizes exactly one filesystem side effect.
/// The current and next journal are bound to the same live operation/lease,
/// and the next payload may differ only by sequence, update time, and the one
/// legal mutation checkpoint represented here.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidatedMutationTransition {
    current: LifecycleJournal,
    next: LifecycleJournal,
    current_journal_fingerprint: String,
    mutation_index: usize,
    side_effect: MutationSideEffect,
}

impl ValidatedMutationTransition {
    pub fn new(
        current: &LifecycleJournal,
        next: &LifecycleJournal,
        record: &OperationRecord,
        lease: &OperationLease,
        now_ms: u64,
        mutation_index: usize,
        side_effect: MutationSideEffect,
    ) -> Result<Self, SchemaError> {
        validate_journal_binding(current, record, lease, now_ms)?;
        validate_journal_binding(next, record, lease, now_ms)?;
        if record.state.terminal()
            || !record.request.intent().kind.mutates_files()
            || current.phase == OperationPhase::Complete
            || next.phase == OperationPhase::Complete
            || current.journal_sequence.checked_add(1) != Some(next.journal_sequence)
            || next.updated_at_ms < current.updated_at_ms
        {
            return Err(SchemaError::InvalidDocument("mutation authority"));
        }

        let mutation = current
            .mutations
            .get(mutation_index)
            .ok_or(SchemaError::InvalidDocument("mutation index"))?;
        let next_checkpoint = match (
            side_effect,
            current.phase,
            mutation.action,
            mutation.checkpoint,
        ) {
            (
                MutationSideEffect::Publish,
                OperationPhase::Applying,
                MutationAction::Create,
                MutationCheckpoint::Staged,
            )
            | (
                MutationSideEffect::Publish,
                OperationPhase::Applying,
                MutationAction::Replace,
                MutationCheckpoint::BackupVerified,
            )
            | (
                MutationSideEffect::Remove,
                OperationPhase::Applying,
                MutationAction::Delete,
                MutationCheckpoint::BackupVerified,
            ) => MutationCheckpoint::Applied,
            (
                MutationSideEffect::Remove,
                OperationPhase::RollingBack,
                MutationAction::Create,
                MutationCheckpoint::Applied | MutationCheckpoint::OutputVerified,
            )
            | (
                MutationSideEffect::RestoreBackup,
                OperationPhase::RollingBack,
                MutationAction::Replace | MutationAction::Delete,
                MutationCheckpoint::Applied | MutationCheckpoint::OutputVerified,
            ) => MutationCheckpoint::RolledBack,
            _ => {
                return Err(SchemaError::InvalidDocument(
                    "illegal mutation checkpoint transition",
                ));
            }
        };

        let mut expected = current.clone().into_payload();
        expected.journal_sequence = next.journal_sequence;
        expected.updated_at_ms = next.updated_at_ms;
        expected.mutations[mutation_index].checkpoint = next_checkpoint;
        if next.clone().into_payload() != expected {
            return Err(SchemaError::InvalidDocument(
                "mutation transition changed unrelated journal state",
            ));
        }

        let current_journal_fingerprint = current.canonical_fingerprint()?;
        Ok(Self {
            current: current.clone(),
            next: next.clone(),
            current_journal_fingerprint,
            mutation_index,
            side_effect,
        })
    }

    #[must_use]
    pub fn current_journal(&self) -> &LifecycleJournal {
        &self.current
    }

    #[must_use]
    pub fn next_journal(&self) -> &LifecycleJournal {
        &self.next
    }

    #[must_use]
    pub fn current_journal_fingerprint(&self) -> &str {
        &self.current_journal_fingerprint
    }

    #[must_use]
    pub const fn mutation_index(&self) -> usize {
        self.mutation_index
    }

    #[must_use]
    pub const fn side_effect(&self) -> MutationSideEffect {
        self.side_effect
    }

    #[must_use]
    pub fn mutation(&self) -> &JournalMutation {
        &self.current.mutations[self.mutation_index]
    }

    fn validate_snapshot_location(
        snapshot: &ObservationSnapshot,
        root: &RootIdentity,
        path: &ValidatedRelativePath,
        path_identity_key: Option<&str>,
    ) -> Result<(), FilesystemBoundaryError> {
        snapshot
            .validate()
            .map_err(|_| FilesystemBoundaryError::ObservationChanged)?;
        if &snapshot.root_identity != root {
            return Err(FilesystemBoundaryError::RootIdentityChanged);
        }
        if &snapshot.path != path {
            return Err(FilesystemBoundaryError::ObservationChanged);
        }
        if path_identity_key.is_some_and(|expected| snapshot.path_identity_key != expected) {
            return Err(FilesystemBoundaryError::UnsafeAlias);
        }
        Ok(())
    }

    fn require_regular_hash(
        state: &ObservedFileState,
        expected_sha256: &str,
        mismatch: FilesystemBoundaryError,
    ) -> Result<(), FilesystemBoundaryError> {
        match state {
            ObservedFileState::Regular {
                sha256,
                link_count: 1,
                ..
            } if sha256.eq_ignore_ascii_case(expected_sha256) => Ok(()),
            ObservedFileState::Regular { link_count, .. } if *link_count != 1 => {
                Err(FilesystemBoundaryError::UnsafeAlias)
            }
            _ => Err(mismatch),
        }
    }

    pub fn validate_publication(
        &self,
        staged: &ObservationSnapshot,
        destination: &ObservationSnapshot,
    ) -> Result<String, FilesystemBoundaryError> {
        if self.side_effect != MutationSideEffect::Publish {
            return Err(FilesystemBoundaryError::VerificationFailed);
        }
        let mutation = self.mutation();
        let staging_path = mutation
            .staging_path
            .as_ref()
            .ok_or(FilesystemBoundaryError::VerificationFailed)?;
        let expected_sha256 = mutation
            .expected_sha256
            .as_deref()
            .ok_or(FilesystemBoundaryError::VerificationFailed)?;
        Self::validate_snapshot_location(staged, &self.current.staging_root, staging_path, None)?;
        Self::require_regular_hash(
            &staged.state,
            expected_sha256,
            FilesystemBoundaryError::VerificationFailed,
        )?;
        Self::validate_snapshot_location(
            destination,
            &self.current.transaction_root,
            &mutation.path,
            Some(&mutation.path_identity_key),
        )?;
        match mutation.action {
            MutationAction::Create if destination.state == ObservedFileState::Missing => {}
            MutationAction::Replace => Self::require_regular_hash(
                &destination.state,
                mutation
                    .previous_sha256
                    .as_deref()
                    .ok_or(FilesystemBoundaryError::ObservationChanged)?,
                FilesystemBoundaryError::ObservationChanged,
            )?,
            _ => return Err(FilesystemBoundaryError::ObservationChanged),
        }
        Ok(expected_sha256.to_ascii_lowercase())
    }

    pub fn validate_removal(
        &self,
        destination: &ObservationSnapshot,
    ) -> Result<(), FilesystemBoundaryError> {
        if self.side_effect != MutationSideEffect::Remove {
            return Err(FilesystemBoundaryError::VerificationFailed);
        }
        let mutation = self.mutation();
        Self::validate_snapshot_location(
            destination,
            &self.current.transaction_root,
            &mutation.path,
            Some(&mutation.path_identity_key),
        )?;
        let expected = match (self.current.phase, mutation.action) {
            (OperationPhase::Applying, MutationAction::Delete) => {
                mutation.previous_sha256.as_deref()
            }
            (OperationPhase::RollingBack, MutationAction::Create) => {
                mutation.expected_sha256.as_deref()
            }
            _ => None,
        }
        .ok_or(FilesystemBoundaryError::ObservationChanged)?;
        Self::require_regular_hash(
            &destination.state,
            expected,
            FilesystemBoundaryError::ObservationChanged,
        )
    }

    pub fn validate_backup_restoration(
        &self,
        backup: &ObservationSnapshot,
        destination: &ObservationSnapshot,
    ) -> Result<String, FilesystemBoundaryError> {
        if self.side_effect != MutationSideEffect::RestoreBackup {
            return Err(FilesystemBoundaryError::VerificationFailed);
        }
        let mutation = self.mutation();
        let backup_path = mutation
            .backup_path
            .as_ref()
            .ok_or(FilesystemBoundaryError::VerificationFailed)?;
        let backup_sha256 = mutation
            .backup_sha256
            .as_deref()
            .ok_or(FilesystemBoundaryError::VerificationFailed)?;
        Self::validate_snapshot_location(backup, &self.current.backup_root, backup_path, None)?;
        Self::require_regular_hash(
            &backup.state,
            backup_sha256,
            FilesystemBoundaryError::VerificationFailed,
        )?;
        Self::validate_snapshot_location(
            destination,
            &self.current.transaction_root,
            &mutation.path,
            Some(&mutation.path_identity_key),
        )?;
        match mutation.action {
            MutationAction::Replace => Self::require_regular_hash(
                &destination.state,
                mutation
                    .expected_sha256
                    .as_deref()
                    .ok_or(FilesystemBoundaryError::ObservationChanged)?,
                FilesystemBoundaryError::ObservationChanged,
            )?,
            MutationAction::Delete if destination.state == ObservedFileState::Missing => {}
            _ => return Err(FilesystemBoundaryError::ObservationChanged),
        }
        Ok(backup_sha256.to_ascii_lowercase())
    }
}

/// Atomically fences an interrupted writer, binds a fresh recovery lease, and
/// moves its exact persisted journal into `RollingBack` before uncertain-effect
/// reconciliation. No expired lease is trusted during this transfer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidatedRecoveryRebind {
    stalled_journal: LifecycleJournal,
    stalled_record: OperationRecord,
    recovery_journal: LifecycleJournal,
    stalled_journal_fingerprint: String,
    recovery_record: OperationRecord,
    recovery_lease: OperationLease,
}

impl ValidatedRecoveryRebind {
    pub fn new(
        stalled_journal: &LifecycleJournal,
        stalled_record: &OperationRecord,
        recovery_journal: &LifecycleJournal,
        recovery_record: &OperationRecord,
        recovery_lease: &OperationLease,
        now_ms: u64,
    ) -> Result<Self, SchemaError> {
        stalled_journal.validate()?;
        stalled_record.validate()?;
        recovery_journal.validate()?;
        recovery_record.validate()?;
        recovery_lease.validate()?;
        let request = &stalled_record.request;
        let stalled_identity_is_bound =
            journal_record_state_is_consistent(stalled_journal, stalled_record)
                && stalled_journal.operation_id == request.operation_id()
                && stalled_journal.idempotency_key == request.idempotency_key()
                && stalled_journal
                    .request_fingerprint
                    .eq_ignore_ascii_case(request.request_fingerprint())
                && stalled_journal.installation_id == request.intent().installation_id
                && stalled_journal.operation == request.intent().kind
                && stalled_journal.operation_revision == stalled_record.revision
                && stalled_journal.fencing_token == stalled_record.fencing_token;
        let recovery_revision = stalled_record.revision;
        let next_attempt = stalled_journal.recovery_attempts.saturating_add(1);
        let recovery_phase = if stalled_journal.phase == OperationPhase::CleaningUp {
            OperationPhase::CleaningUp
        } else {
            match stalled_journal.recovery_disposition() {
                JournalDisposition::RollBack => OperationPhase::RollingBack,
                JournalDisposition::FinalizeVerifiedCommit => OperationPhase::Committing,
                JournalDisposition::Complete => {
                    return Err(SchemaError::InvalidDocument("recovery rebind authority"));
                }
            }
        };
        let recovery_record_is_derived = recovery_record.request == stalled_record.request
            && recovery_record.state == OperationState::RecoveryRequired
            && recovery_record.phase == recovery_phase
            && recovery_record.revision == recovery_revision
            && recovery_record.fencing_token == stalled_record.fencing_token
            && recovery_record.created_at_ms == stalled_record.created_at_ms
            && recovery_record.updated_at_ms >= stalled_record.updated_at_ms
            && recovery_record.result_fingerprint.is_none()
            && recovery_record.error.as_ref().is_none_or(|error| {
                error.code == crate::ProductErrorCode::RecoveryRequired
                    && error.operation_id.as_deref() == Some(request.operation_id())
            });
        if !stalled_identity_is_bound
            || stalled_record.state.terminal()
            || stalled_journal.phase == OperationPhase::Complete
            || !request.intent().kind.mutates_files()
            || !recovery_record_is_derived
            || recovery_lease.lease_id == stalled_journal.lease_id
        {
            return Err(SchemaError::InvalidDocument("recovery rebind authority"));
        }

        let mut expected = stalled_journal.clone().into_payload();
        expected.journal_sequence = stalled_journal.journal_sequence;
        expected.lease_id = recovery_lease.lease_id.clone();
        expected.recovery_chain_sha256 =
            stalled_journal.next_recovery_chain_sha256(&recovery_lease.lease_id)?;
        expected.operation_revision = recovery_record.revision;
        expected.fencing_token = recovery_record.fencing_token;
        expected.phase = recovery_phase;
        expected.updated_at_ms = recovery_journal.updated_at_ms;
        expected.recovery_attempts = next_attempt;
        if stalled_journal.journal_sequence != recovery_journal.journal_sequence
            || recovery_journal.updated_at_ms < stalled_journal.updated_at_ms
            || recovery_journal.clone().into_payload() != expected
        {
            return Err(SchemaError::InvalidDocument(
                "recovery rebind changed unrelated journal state",
            ));
        }
        validate_journal_binding(recovery_journal, recovery_record, recovery_lease, now_ms)?;

        Ok(Self {
            stalled_journal: stalled_journal.clone(),
            stalled_record: stalled_record.clone(),
            recovery_journal: recovery_journal.clone(),
            stalled_journal_fingerprint: stalled_journal.canonical_fingerprint()?,
            recovery_record: recovery_record.clone(),
            recovery_lease: recovery_lease.clone(),
        })
    }

    #[must_use]
    pub fn stalled_journal(&self) -> &LifecycleJournal {
        &self.stalled_journal
    }

    #[must_use]
    pub fn recovery_journal(&self) -> &LifecycleJournal {
        &self.recovery_journal
    }

    #[must_use]
    pub fn stalled_record(&self) -> &OperationRecord {
        &self.stalled_record
    }

    #[must_use]
    pub fn stalled_journal_fingerprint(&self) -> &str {
        &self.stalled_journal_fingerprint
    }

    #[must_use]
    pub fn recovery_record(&self) -> &OperationRecord {
        &self.recovery_record
    }

    #[must_use]
    pub fn recovery_lease(&self) -> &OperationLease {
        &self.recovery_lease
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReconciliationOutcome {
    EffectApplied,
    EffectNotApplied,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReconciliationScope {
    /// A forward create/replace/delete may have landed before its journal CAS.
    ForwardMutation,
    /// A rollback remove/restore may have landed before its journal CAS.
    Rollback,
    /// The checkpoint proves no destination mutation could have started.
    PreEffect,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReconciliationDecision {
    mutation_index: usize,
    scope: ReconciliationScope,
    outcome: ReconciliationOutcome,
}

impl ReconciliationDecision {
    #[must_use]
    pub const fn new(
        mutation_index: usize,
        scope: ReconciliationScope,
        outcome: ReconciliationOutcome,
    ) -> Self {
        Self {
            mutation_index,
            scope,
            outcome,
        }
    }
}

/// Resolves the only intentionally uncertain window: a process may stop after
/// a filesystem effect is durably visible but before its journal CAS. Recovery
/// first moves the journal into `RollingBack`, observes the exact destination
/// without following links, then uses this value to record whether the effect
/// landed. Rollback-side reconciliation is persisted only when the rollback
/// effect landed. If it did not land, callers retry the ordinary guarded
/// rollback directly so the journal has no sequence-consuming self-loop.
/// Valid pre-effect checkpoints are recorded as `NoEffect` without mutating
/// the destination.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidatedMutationReconciliation {
    current: LifecycleJournal,
    next: LifecycleJournal,
    current_journal_fingerprint: String,
    mutation_index: usize,
    scope: ReconciliationScope,
    outcome: ReconciliationOutcome,
}

impl ValidatedMutationReconciliation {
    pub fn new(
        current: &LifecycleJournal,
        next: &LifecycleJournal,
        record: &OperationRecord,
        lease: &OperationLease,
        now_ms: u64,
        decision: ReconciliationDecision,
    ) -> Result<Self, SchemaError> {
        let ReconciliationDecision {
            mutation_index,
            scope,
            outcome,
        } = decision;
        validate_journal_binding(current, record, lease, now_ms)?;
        validate_journal_binding(next, record, lease, now_ms)?;
        if record.state.terminal()
            || !record.request.intent().kind.mutates_files()
            || current.phase != OperationPhase::RollingBack
            || next.phase != OperationPhase::RollingBack
            || current.journal_sequence.checked_add(1) != Some(next.journal_sequence)
            || next.updated_at_ms < current.updated_at_ms
        {
            return Err(SchemaError::InvalidDocument(
                "mutation reconciliation authority",
            ));
        }

        let mutation = current
            .mutations
            .get(mutation_index)
            .ok_or(SchemaError::InvalidDocument("mutation index"))?;
        let checkpoint_is_eligible = match scope {
            ReconciliationScope::ForwardMutation => match mutation.action {
                MutationAction::Create => mutation.checkpoint == MutationCheckpoint::Staged,
                MutationAction::Replace | MutationAction::Delete => {
                    mutation.checkpoint == MutationCheckpoint::BackupVerified
                }
            },
            ReconciliationScope::Rollback => matches!(
                mutation.checkpoint,
                MutationCheckpoint::Applied | MutationCheckpoint::OutputVerified
            ),
            ReconciliationScope::PreEffect => {
                mutation.checkpoint == MutationCheckpoint::Planned
                    || (mutation.action == MutationAction::Replace
                        && mutation.checkpoint == MutationCheckpoint::Staged)
            }
        };
        if !checkpoint_is_eligible
            || (scope == ReconciliationScope::PreEffect
                && outcome != ReconciliationOutcome::EffectNotApplied)
            || (scope == ReconciliationScope::Rollback
                && outcome == ReconciliationOutcome::EffectNotApplied)
        {
            return Err(SchemaError::InvalidDocument(
                "mutation checkpoint is not uncertain",
            ));
        }
        let reconciled_checkpoint = match (scope, outcome) {
            (ReconciliationScope::ForwardMutation, ReconciliationOutcome::EffectApplied) => {
                MutationCheckpoint::Applied
            }
            (ReconciliationScope::ForwardMutation, ReconciliationOutcome::EffectNotApplied)
            | (ReconciliationScope::Rollback, ReconciliationOutcome::EffectApplied) => {
                MutationCheckpoint::RolledBack
            }
            (ReconciliationScope::PreEffect, ReconciliationOutcome::EffectNotApplied)
            | (ReconciliationScope::PreEffect, ReconciliationOutcome::EffectApplied) => {
                MutationCheckpoint::NoEffect
            }
            (ReconciliationScope::Rollback, ReconciliationOutcome::EffectNotApplied) => {
                return Err(SchemaError::InvalidDocument(
                    "rollback effect absence must retry without reconciliation",
                ));
            }
        };
        let mut expected = current.clone().into_payload();
        expected.journal_sequence = next.journal_sequence;
        expected.updated_at_ms = next.updated_at_ms;
        expected.mutations[mutation_index].checkpoint = reconciled_checkpoint;
        if next.clone().into_payload() != expected {
            return Err(SchemaError::InvalidDocument(
                "reconciliation changed unrelated journal state",
            ));
        }

        Ok(Self {
            current: current.clone(),
            next: next.clone(),
            current_journal_fingerprint: current.canonical_fingerprint()?,
            mutation_index,
            scope,
            outcome,
        })
    }

    #[must_use]
    pub fn current_journal(&self) -> &LifecycleJournal {
        &self.current
    }

    #[must_use]
    pub fn next_journal(&self) -> &LifecycleJournal {
        &self.next
    }

    #[must_use]
    pub fn current_journal_fingerprint(&self) -> &str {
        &self.current_journal_fingerprint
    }

    #[must_use]
    pub const fn mutation_index(&self) -> usize {
        self.mutation_index
    }

    #[must_use]
    pub const fn outcome(&self) -> ReconciliationOutcome {
        self.outcome
    }

    #[must_use]
    pub const fn scope(&self) -> ReconciliationScope {
        self.scope
    }

    #[must_use]
    pub fn mutation(&self) -> &JournalMutation {
        &self.current.mutations[self.mutation_index]
    }

    pub fn validate_destination_observation(
        &self,
        destination: &ObservationSnapshot,
    ) -> Result<(), FilesystemBoundaryError> {
        let mutation = self.mutation();
        ValidatedMutationTransition::validate_snapshot_location(
            destination,
            &self.current.transaction_root,
            &mutation.path,
            Some(&mutation.path_identity_key),
        )?;
        let expected_hash = match (self.scope, self.outcome, mutation.action) {
            (
                ReconciliationScope::ForwardMutation,
                ReconciliationOutcome::EffectApplied,
                MutationAction::Create | MutationAction::Replace,
            ) => mutation.expected_sha256.as_deref(),
            (
                ReconciliationScope::ForwardMutation | ReconciliationScope::PreEffect,
                ReconciliationOutcome::EffectNotApplied,
                MutationAction::Replace | MutationAction::Delete,
            )
            | (
                ReconciliationScope::Rollback,
                ReconciliationOutcome::EffectApplied,
                MutationAction::Replace | MutationAction::Delete,
            ) => mutation.previous_sha256.as_deref(),
            (
                ReconciliationScope::ForwardMutation,
                ReconciliationOutcome::EffectApplied,
                MutationAction::Delete,
            )
            | (
                ReconciliationScope::ForwardMutation | ReconciliationScope::PreEffect,
                ReconciliationOutcome::EffectNotApplied,
                MutationAction::Create,
            )
            | (
                ReconciliationScope::Rollback,
                ReconciliationOutcome::EffectApplied,
                MutationAction::Create,
            ) => {
                if destination.state == ObservedFileState::Missing {
                    return Ok(());
                }
                return Err(FilesystemBoundaryError::ObservationChanged);
            }
            (ReconciliationScope::Rollback, ReconciliationOutcome::EffectNotApplied, _) => {
                return Err(FilesystemBoundaryError::ObservationChanged)
            }
            (ReconciliationScope::PreEffect, ReconciliationOutcome::EffectApplied, _) => {
                return Err(FilesystemBoundaryError::ObservationChanged)
            }
        }
        .ok_or(FilesystemBoundaryError::ObservationChanged)?;
        ValidatedMutationTransition::require_regular_hash(
            &destination.state,
            expected_hash,
            FilesystemBoundaryError::ObservationChanged,
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublicationReceipt {
    pub root_identity: RootIdentity,
    pub path: ValidatedRelativePath,
    pub path_identity_key: String,
    pub sha256: Option<String>,
    pub operation_id: String,
    pub lease_id: String,
    pub fencing_token: u64,
    pub operation_revision: u64,
    pub journal_sequence: u64,
}

/// Runtime observation tokens are intentionally opaque to lifecycle callers.
/// Only the filesystem boundary implementation can mint one.
pub trait RootBoundObservation {
    fn snapshot(&self) -> &ObservationSnapshot;
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum MutationFenceError {
    #[error("operation lease is no longer current")]
    LostLease,
    #[error("operation lease expired")]
    Expired,
    #[error("operation revision is stale")]
    StaleOperationRevision,
    #[error("journal sequence is stale")]
    StaleJournalSequence,
    #[error("journal checkpoint is invalid")]
    InvalidJournal,
    #[error("durable mutation store failed")]
    Store,
}

/// An implementation holds the installation's exclusive durable mutation lock
/// for this guard's entire lifetime. No newer fencing token may be issued until
/// the filesystem side effect is verified and the following journal checkpoint
/// has been durably compare-and-swapped.
pub trait LifecycleMutationGuard {
    fn operation_id(&self) -> &str;
    fn installation_id(&self) -> &str;
    fn lease_id(&self) -> &str;
    fn fencing_token(&self) -> u64;
    fn operation_revision(&self) -> u64;
    fn journal_sequence(&self) -> u64;
    /// Canonical digest of the complete journal payload loaded while acquiring
    /// the exclusive lock, not merely its identity fields and sequence.
    fn locked_journal_fingerprint(&self) -> &str;

    /// Rechecks lease ID/token, expiry, operation revision, and journal
    /// sequence while the exclusive lock is still held.
    fn assert_current(&mut self, now_ms: u64) -> Result<(), MutationFenceError>;

    /// Fsyncs and CASes current sequence to current sequence + 1 after the side
    /// effect. The next journal must remain bound to this guard.
    fn checkpoint_after_side_effect(
        &mut self,
        now_ms: u64,
        transition: &ValidatedMutationTransition,
    ) -> Result<(), MutationFenceError>;

    /// Fsyncs and CASes a journal-only uncertain-effect reconciliation while
    /// retaining the same exclusive lock and full-journal binding.
    fn checkpoint_after_reconciliation(
        &mut self,
        now_ms: u64,
        reconciliation: &ValidatedMutationReconciliation,
    ) -> Result<(), MutationFenceError>;
}

/// Durable store boundary for one mutation. The implementation atomically
/// reloads the current lease, operation record, and journal; validates their
/// aggregate binding; rejects any revision/sequence mismatch; and returns a
/// guard that retains the exclusive cross-process lock until it is dropped.
pub trait LifecycleTransactionStore: crate::OperationStore {
    type Guard<'a>: LifecycleMutationGuard
    where
        Self: 'a;

    fn lock_mutation<'a>(
        &'a mut self,
        lease: &OperationLease,
        expected_record: &OperationRecord,
        expected_journal: &LifecycleJournal,
        now_ms: u64,
    ) -> Result<Self::Guard<'a>, <Self as crate::OperationStore>::Error>;

    /// Atomically compare-and-swaps the complete stalled journal, operation
    /// record, fresh recovery lease, and rolling-back journal described by
    /// `rebind`, then returns a guard locked to the recovery journal digest.
    fn rebind_and_lock_recovery<'a>(
        &'a mut self,
        rebind: &ValidatedRecoveryRebind,
        now_ms: u64,
    ) -> Result<Self::Guard<'a>, <Self as crate::OperationStore>::Error>;
}

/// Capability boundary required by lifecycle runtimes. Implementations must
/// bind all operations to opened root/parent identities and use no-follow or
/// equivalent platform primitives. Preflight path inspection alone is not an
/// implementation of this trait. Every mutating method must reassert the
/// current guard immediately before touching the filesystem, keep that guard
/// alive across output verification, and durably checkpoint the journal before
/// returning success.
pub trait LifecycleFilesystemBoundary<G: LifecycleMutationGuard> {
    type Observation: RootBoundObservation;

    fn root_identity(&self) -> Result<RootIdentity, FilesystemBoundaryError>;

    fn observe_no_follow(
        &self,
        expected_root: &RootIdentity,
        path: &ValidatedRelativePath,
    ) -> Result<Self::Observation, FilesystemBoundaryError>;

    fn publish_verified(
        &mut self,
        guard: &mut G,
        now_ms: u64,
        staged: &Self::Observation,
        destination: &Self::Observation,
        transition: &ValidatedMutationTransition,
    ) -> Result<PublicationReceipt, FilesystemBoundaryError>;

    fn remove_verified(
        &mut self,
        guard: &mut G,
        now_ms: u64,
        destination: &Self::Observation,
        transition: &ValidatedMutationTransition,
    ) -> Result<PublicationReceipt, FilesystemBoundaryError>;

    fn restore_verified_backup(
        &mut self,
        guard: &mut G,
        now_ms: u64,
        backup: &Self::Observation,
        destination: &Self::Observation,
        transition: &ValidatedMutationTransition,
    ) -> Result<PublicationReceipt, FilesystemBoundaryError>;

    fn reconcile_uncertain_effect(
        &mut self,
        guard: &mut G,
        now_ms: u64,
        destination: &Self::Observation,
        reconciliation: &ValidatedMutationReconciliation,
    ) -> Result<PublicationReceipt, FilesystemBoundaryError>;
}
