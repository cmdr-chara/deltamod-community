use crate::{
    hex_digest, valid_id, ActiveProfilePointer, DurableLifecycleStore, DurableMutationGuard,
    FaultPoint, InstallationManifest, PlanError, ProfileLockfile, ProfilePreflightDisposition,
    ProfileSwitchPlan, RecoveryGenerationSnapshot, StagingSource, StoreError, Terminalization,
    ValidatedInstallPlan, ValidatedRepairPlan, ValidatedUninstallPlan,
};
use deltamod_product_contracts::{
    analyze_install_claims, plan_uninstall_claim, AcquireOutcome, ClaimAction, ClaimAnalysis,
    ConflictReason, ConflictReport, ConflictReportPayload, FileClaim, FileConflict,
    FilesystemBoundaryError, InstallationClaimsLedger, InstallationClaimsLedgerPayload,
    InstalledFileRef, InstalledModPayload, InstalledModRecord, JournalDisposition, JournalMutation,
    LifecycleFilesystemBoundary, LifecycleJournal, LifecycleJournalPayload, LifecycleOperationKind,
    LifecycleTransactionStore, ManifestCommitState, MutationAction, MutationCheckpoint,
    MutationSideEffect, ObservationSnapshot, ObservedFileState, OperationLease, OperationPhase,
    OperationRecord, OperationRequest, OperationState, OperationStore, ProductError,
    ProductErrorCode, ProductErrorPayload, ProposedClaim, PublicationReceipt,
    ReconciliationDecision, ReconciliationOutcome, ReconciliationScope, RecoveryAction,
    RootBoundObservation, RootIdentity, UninstallAction, ValidatedMutationReconciliation,
    ValidatedMutationTransition, ValidatedRecoveryRebind, ValidatedRelativePath,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutionIdentity {
    pub owner_instance_id: String,
    pub lease_id: String,
    pub recovery_generation_id: String,
    pub now_ms: u64,
    pub lease_ttl_ms: u64,
}

impl ExecutionIdentity {
    fn validate(&self) -> bool {
        valid_id(&self.owner_instance_id, 128)
            && valid_id(&self.lease_id, 128)
            && valid_id(&self.recovery_generation_id, 128)
            && self.lease_ttl_ms > 0
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceRoots {
    pub transaction: RootIdentity,
    pub staging: RootIdentity,
    pub backup: RootIdentity,
}

impl WorkspaceRoots {
    fn validate(&self) -> bool {
        self.transaction.validate().is_ok()
            && self.staging.validate().is_ok()
            && self.backup.validate().is_ok()
            && !self.transaction.same_filesystem_object(&self.staging)
            && !self.transaction.same_filesystem_object(&self.backup)
            && !self.staging.same_filesystem_object(&self.backup)
            && !self
                .transaction
                .canonical_path_sha256
                .eq_ignore_ascii_case(&self.staging.canonical_path_sha256)
            && !self
                .transaction
                .canonical_path_sha256
                .eq_ignore_ascii_case(&self.backup.canonical_path_sha256)
            && !self
                .staging
                .canonical_path_sha256
                .eq_ignore_ascii_case(&self.backup.canonical_path_sha256)
    }
}

/// Non-destination workspace capabilities. Destination publication, removal,
/// and restoration are deliberately absent: those effects must go through
/// [`LifecycleFilesystemBoundary`] with a durable mutation guard.
pub trait LifecycleWorkspace {
    fn transaction_root_identity(&self) -> Result<RootIdentity, FilesystemBoundaryError>;

    fn observe_preflight_no_follow(
        &self,
        expected_root: &RootIdentity,
        path: &ValidatedRelativePath,
    ) -> Result<ObservationSnapshot, FilesystemBoundaryError>;

    fn prepare_workspace(
        &mut self,
        operation_id: &str,
        recovery_generation_id: &str,
        expected_transaction_root: &RootIdentity,
    ) -> Result<WorkspaceRoots, FilesystemBoundaryError>;

    fn stage_file(
        &mut self,
        staging_root: &RootIdentity,
        staging_path: &ValidatedRelativePath,
        source: &StagingSource,
        expected_sha256: &str,
    ) -> Result<ObservationSnapshot, FilesystemBoundaryError>;

    fn backup_file(
        &mut self,
        transaction_root: &RootIdentity,
        destination_path: &ValidatedRelativePath,
        backup_root: &RootIdentity,
        backup_path: &ValidatedRelativePath,
        expected_sha256: &str,
    ) -> Result<ObservationSnapshot, FilesystemBoundaryError>;

    /// Removes staging data. `retain_backup` preserves a completed recovery
    /// generation; rollback removes the incomplete backup workspace as well.
    fn cleanup_workspace(
        &mut self,
        roots: &WorkspaceRoots,
        operation_id: &str,
        recovery_generation_id: &str,
        retain_backup: bool,
    ) -> Result<(), FilesystemBoundaryError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreflightFileAction {
    Create,
    Replace,
    CoOwnIdentical,
    Delete,
    KeepForOtherOwners,
    AlreadyMissing,
    Unchanged,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreflightFile {
    pub path: ValidatedRelativePath,
    pub path_identity_key: String,
    pub action: PreflightFileAction,
    pub previous_sha256: Option<String>,
    pub proposed_sha256: Option<String>,
    pub existing_owners: BTreeSet<String>,
    pub backup_required: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreflightReport {
    pub operation_id: String,
    pub installation_id: String,
    pub kind: LifecycleOperationKind,
    pub provider: Option<deltamod_product_contracts::ProviderRef>,
    pub version: Option<String>,
    pub file_plan_fingerprint: Option<String>,
    pub files: Vec<PreflightFile>,
    pub staging_bytes: u64,
    pub backup_files: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LifecycleOutcome {
    Succeeded {
        operation: Box<OperationRecord>,
        journal: Option<Box<LifecycleJournal>>,
        preflight: Box<PreflightReport>,
    },
    Existing {
        operation: Box<OperationRecord>,
    },
    Busy {
        active_operation_id: String,
        expires_at_ms: u64,
        error: Box<ProductError>,
    },
    Rejected {
        operation: Option<Box<OperationRecord>>,
        error: Box<ProductError>,
        conflict: Option<Box<ConflictReport>>,
        preflight: Option<Box<PreflightReport>>,
    },
    RecoveryRequired {
        operation: Box<OperationRecord>,
        journal: Option<Box<LifecycleJournal>>,
        error: Box<ProductError>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StartupRecoveryOutcome {
    Recovered {
        operation: Box<OperationRecord>,
        journal: Option<Box<LifecycleJournal>>,
        disposition: JournalDisposition,
    },
    Active {
        operation: Box<OperationRecord>,
        expires_at_ms: u64,
    },
    Blocked {
        operation: Box<OperationRecord>,
        journal: Option<Box<LifecycleJournal>>,
        error: Box<ProductError>,
    },
    StoreBlocked {
        error: Box<ProductError>,
    },
}

#[derive(Debug)]
struct PreparedMutation {
    mutation: JournalMutation,
    source: Option<StagingSource>,
}

#[derive(Debug)]
struct PreparedOperation {
    request: OperationRequest,
    record: OperationRecord,
    lease: OperationLease,
    previous_manifest: Option<InstallationManifest>,
    target_manifest: InstallationManifest,
    transaction_root: RootIdentity,
    manifest_only_observations: Vec<ObservationSnapshot>,
    mutations: Vec<PreparedMutation>,
    preflight: PreflightReport,
    profile_commit: Option<PreparedProfileCommit>,
}

#[derive(Debug)]
struct PreparedProfileCommit {
    plan_fingerprint: String,
    previous: Option<ActiveProfilePointer>,
    target: ActiveProfilePointer,
    exact_noop: bool,
}

#[derive(Debug)]
struct PreflightFailure {
    error: Box<ProductError>,
    conflict: Option<Box<ConflictReport>>,
    report: Option<Box<PreflightReport>>,
}

#[derive(Debug)]
enum ExecutionFailure {
    Store(StoreError),
    Filesystem(FilesystemBoundaryError),
}

type ForwardResult = Result<
    (OperationRecord, LifecycleJournal, PreflightReport),
    Box<(OperationRecord, LifecycleJournal, ExecutionFailure)>,
>;
type RecoveryResumeResult = Result<
    (OperationRecord, LifecycleJournal),
    Box<(OperationRecord, LifecycleJournal, ProductErrorCode)>,
>;

impl From<StoreError> for ExecutionFailure {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<FilesystemBoundaryError> for ExecutionFailure {
    fn from(error: FilesystemBoundaryError) -> Self {
        Self::Filesystem(error)
    }
}

mod execution_recovery;
mod operations;
mod preflight;

#[derive(Debug)]
pub struct ReleaseARuntime {
    store: DurableLifecycleStore,
}

impl ReleaseARuntime {
    #[must_use]
    pub fn new(store: DurableLifecycleStore) -> Self {
        Self { store }
    }

    #[must_use]
    pub fn store(&self) -> &DurableLifecycleStore {
        &self.store
    }

    pub fn store_mut(&mut self) -> &mut DurableLifecycleStore {
        &mut self.store
    }
}

fn apply_forward_effect<'guard, W>(
    store: &'guard mut DurableLifecycleStore,
    workspace: &mut W,
    lease: &OperationLease,
    record: &OperationRecord,
    journal: &LifecycleJournal,
    transition: &ValidatedMutationTransition,
    now_ms: u64,
) -> Result<PublicationReceipt, ExecutionFailure>
where
    W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
{
    let mutation = transition.mutation();
    let mut guard = store.lock_mutation(lease, record, journal, now_ms)?;
    let destination = workspace.observe_no_follow(&journal.transaction_root, &mutation.path)?;
    match mutation.action {
        MutationAction::Create | MutationAction::Replace => {
            let staging_path = mutation
                .staging_path
                .as_ref()
                .ok_or(FilesystemBoundaryError::VerificationFailed)?;
            let staged = workspace.observe_no_follow(&journal.staging_root, staging_path)?;
            workspace
                .publish_verified(&mut guard, now_ms, &staged, &destination, transition)
                .map_err(ExecutionFailure::from)
        }
        MutationAction::Delete => workspace
            .remove_verified(&mut guard, now_ms, &destination, transition)
            .map_err(ExecutionFailure::from),
    }
}

fn validate_receipt(
    receipt: &PublicationReceipt,
    next: &LifecycleJournal,
    index: usize,
) -> Result<(), FilesystemBoundaryError> {
    let mutation = &next.mutations[index];
    let expected_hash = match mutation.action {
        MutationAction::Create | MutationAction::Replace => mutation.expected_sha256.as_deref(),
        MutationAction::Delete => None,
    };
    if receipt.root_identity != next.transaction_root
        || receipt.path != mutation.path
        || receipt.path_identity_key != mutation.path_identity_key
        || receipt.sha256.as_deref() != expected_hash
        || receipt.operation_id != next.operation_id
        || receipt.lease_id != next.lease_id
        || receipt.fencing_token != next.fencing_token
        || receipt.operation_revision != next.operation_revision
        || receipt.journal_sequence != next.journal_sequence
    {
        Err(FilesystemBoundaryError::VerificationFailed)
    } else {
        Ok(())
    }
}

fn journal_with_checkpoint(
    journal: &LifecycleJournal,
    index: usize,
    checkpoint: MutationCheckpoint,
    now_ms: u64,
) -> Result<LifecycleJournal, StoreError> {
    let mut payload = journal.clone().into_payload();
    payload.journal_sequence = payload
        .journal_sequence
        .checked_add(1)
        .ok_or(StoreError::SequenceExhausted)?;
    payload.updated_at_ms = now_ms.max(payload.updated_at_ms);
    payload
        .mutations
        .get_mut(index)
        .ok_or(StoreError::InvalidTransition)?
        .checkpoint = checkpoint;
    LifecycleJournal::new(payload).map_err(StoreError::from)
}

fn validate_preflight_observation(
    observation: &ObservationSnapshot,
    root: &RootIdentity,
    path: &ValidatedRelativePath,
    identity_key: &str,
) -> Result<(), FilesystemBoundaryError> {
    observation
        .validate()
        .map_err(|_| FilesystemBoundaryError::ObservationChanged)?;
    if &observation.root_identity != root {
        return Err(FilesystemBoundaryError::RootIdentityChanged);
    }
    if &observation.path != path {
        return Err(FilesystemBoundaryError::ObservationChanged);
    }
    if observation.path_identity_key != identity_key {
        return Err(FilesystemBoundaryError::UnsafeAlias);
    }
    Ok(())
}

fn validate_regular_snapshot(
    observation: &ObservationSnapshot,
    root: &RootIdentity,
    path: &ValidatedRelativePath,
    identity_key: Option<&str>,
    expected_sha256: &str,
) -> Result<(), FilesystemBoundaryError> {
    validate_preflight_observation(
        observation,
        root,
        path,
        identity_key.unwrap_or(&observation.path_identity_key),
    )?;
    match &observation.state {
        ObservedFileState::Regular {
            sha256,
            link_count: 1,
            ..
        } if sha256.eq_ignore_ascii_case(expected_sha256) => Ok(()),
        ObservedFileState::Regular { link_count, .. } if *link_count != 1 => {
            Err(FilesystemBoundaryError::UnsafeAlias)
        }
        _ => Err(FilesystemBoundaryError::VerificationFailed),
    }
}

fn validate_output_observation(
    mutation: &JournalMutation,
    expected_root: &RootIdentity,
    observation: &ObservationSnapshot,
) -> Result<(), FilesystemBoundaryError> {
    if &observation.root_identity != expected_root
        || observation.path != mutation.path
        || observation.path_identity_key != mutation.path_identity_key
    {
        return Err(FilesystemBoundaryError::ObservationChanged);
    }
    match mutation.action {
        MutationAction::Create | MutationAction::Replace => validate_regular_snapshot(
            observation,
            &observation.root_identity,
            &mutation.path,
            Some(&mutation.path_identity_key),
            mutation
                .expected_sha256
                .as_deref()
                .ok_or(FilesystemBoundaryError::VerificationFailed)?,
        ),
        MutationAction::Delete if observation.state == ObservedFileState::Missing => Ok(()),
        MutationAction::Delete => Err(FilesystemBoundaryError::VerificationFailed),
    }
}

fn revalidate_publication_claims<'guard, W>(
    workspace: &W,
    journal: &LifecycleJournal,
    manifest_only_observations: &[ObservationSnapshot],
) -> Result<(), FilesystemBoundaryError>
where
    W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
{
    revalidate_verified_outputs::<W>(workspace, journal)?;
    revalidate_manifest_only_claims::<W>(
        workspace,
        &journal.transaction_root,
        manifest_only_observations,
    )
}

fn revalidate_verified_outputs<'guard, W>(
    workspace: &W,
    journal: &LifecycleJournal,
) -> Result<(), FilesystemBoundaryError>
where
    W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
{
    for mutation in &journal.mutations {
        if mutation.checkpoint != MutationCheckpoint::OutputVerified {
            return Err(FilesystemBoundaryError::VerificationFailed);
        }
        let observation = workspace.observe_no_follow(&journal.transaction_root, &mutation.path)?;
        validate_output_observation(mutation, &journal.transaction_root, observation.snapshot())
            .map_err(|error| match error {
                FilesystemBoundaryError::VerificationFailed => {
                    FilesystemBoundaryError::ObservationChanged
                }
                other => other,
            })?;
    }
    Ok(())
}

fn revalidate_manifest_only_claims<'guard, W>(
    workspace: &W,
    transaction_root: &RootIdentity,
    expected_observations: &[ObservationSnapshot],
) -> Result<(), FilesystemBoundaryError>
where
    W: LifecycleFilesystemBoundary<DurableMutationGuard<'guard>>,
{
    if workspace.root_identity()? != *transaction_root {
        return Err(FilesystemBoundaryError::RootIdentityChanged);
    }
    for expected in expected_observations {
        let current = workspace.observe_no_follow(transaction_root, &expected.path)?;
        let snapshot = current.snapshot();
        validate_preflight_observation(
            snapshot,
            transaction_root,
            &expected.path,
            &expected.path_identity_key,
        )?;
        if snapshot.state != expected.state {
            return Err(FilesystemBoundaryError::ObservationChanged);
        }
    }
    Ok(())
}

fn require_claim_observation(
    claim: Option<&FileClaim>,
    observation: &ObservationSnapshot,
) -> Result<(), FilesystemBoundaryError> {
    match (claim, &observation.state) {
        (None, ObservedFileState::Missing) => Ok(()),
        (
            Some(claim),
            ObservedFileState::Regular {
                sha256,
                link_count: 1,
                ..
            },
        ) if sha256.eq_ignore_ascii_case(&claim.sha256) => Ok(()),
        (_, ObservedFileState::Regular { link_count, .. }) if *link_count != 1 => {
            Err(FilesystemBoundaryError::UnsafeAlias)
        }
        _ => Err(FilesystemBoundaryError::ObservationChanged),
    }
}

fn forward_reconciliation_outcome(
    mutation: &JournalMutation,
    observation: &ObservationSnapshot,
) -> Result<ReconciliationOutcome, FilesystemBoundaryError> {
    let applied = match mutation.action {
        MutationAction::Create | MutationAction::Replace => state_has_hash(
            &observation.state,
            mutation.expected_sha256.as_deref().unwrap_or_default(),
        ),
        MutationAction::Delete => observation.state == ObservedFileState::Missing,
    };
    if applied {
        return Ok(ReconciliationOutcome::EffectApplied);
    }
    let not_applied = match mutation.action {
        MutationAction::Create => observation.state == ObservedFileState::Missing,
        MutationAction::Replace | MutationAction::Delete => state_has_hash(
            &observation.state,
            mutation.previous_sha256.as_deref().unwrap_or_default(),
        ),
    };
    if not_applied {
        Ok(ReconciliationOutcome::EffectNotApplied)
    } else {
        Err(FilesystemBoundaryError::ObservationChanged)
    }
}

fn rollback_effect_landed(
    mutation: &JournalMutation,
    observation: &ObservationSnapshot,
) -> Result<bool, FilesystemBoundaryError> {
    let landed = match mutation.action {
        MutationAction::Create => observation.state == ObservedFileState::Missing,
        MutationAction::Replace | MutationAction::Delete => state_has_hash(
            &observation.state,
            mutation.previous_sha256.as_deref().unwrap_or_default(),
        ),
    };
    if landed {
        return Ok(true);
    }
    let forward = match mutation.action {
        MutationAction::Create | MutationAction::Replace => state_has_hash(
            &observation.state,
            mutation.expected_sha256.as_deref().unwrap_or_default(),
        ),
        MutationAction::Delete => observation.state == ObservedFileState::Missing,
    };
    if forward {
        Ok(false)
    } else {
        Err(FilesystemBoundaryError::ObservationChanged)
    }
}

fn state_has_hash(state: &ObservedFileState, expected: &str) -> bool {
    matches!(
        state,
        ObservedFileState::Regular {
            sha256,
            link_count: 1,
            ..
        } if sha256.eq_ignore_ascii_case(expected)
    )
}

fn generated_path(prefix: &str, index: u32) -> Result<ValidatedRelativePath, PlanError> {
    ValidatedRelativePath::parse(&format!("{prefix}/{index:08}.bin"))
        .map_err(|_| PlanError::InvalidFilePlan)
}

fn next_manifest_generation(previous: Option<&InstallationManifest>) -> Result<u64, StoreError> {
    previous.map_or(Ok(1), |manifest| {
        manifest
            .generation()
            .checked_add(1)
            .ok_or(StoreError::SequenceExhausted)
    })
}

fn preflight_from_claim(
    claim: &FileClaim,
    action: PreflightFileAction,
    backup_required: bool,
) -> PreflightFile {
    PreflightFile {
        path: claim.path.clone(),
        path_identity_key: claim.path_identity_key.clone(),
        action,
        previous_sha256: Some(claim.sha256.clone()),
        proposed_sha256: None,
        existing_owners: claim.owners.clone(),
        backup_required,
    }
}

fn manifest_fingerprint(manifest: &InstallationManifest) -> String {
    manifest.fingerprint()
}

fn validate_target_profile_manifest(
    target: &ProfileLockfile,
    manifest: &InstallationManifest,
) -> Result<(), ()> {
    if target.validate().is_err()
        || target.installation_id != manifest.installation_id()
        || target.mods.len() != manifest.records.len()
    {
        return Err(());
    }
    let records: BTreeMap<_, _> = manifest
        .records
        .iter()
        .map(|record| (record.instance_id.as_str(), record))
        .collect();
    for locked in &target.mods {
        let record = records.get(locked.instance_id.as_str()).ok_or(())?;
        if record.mod_id != locked.mod_id
            || record.display_name != locked.display_name
            || record.version != locked.version
            || record.provider != locked.provider
            || record.archive_sha256.as_deref() != Some(locked.archive_sha256.as_str())
            || record.file_plan_fingerprint != locked.file_plan_fingerprint
        {
            return Err(());
        }
    }
    Ok(())
}

fn recovery_source(
    generation: &RecoveryGenerationSnapshot,
    journal: Option<&LifecycleJournal>,
    target: &FileClaim,
) -> Result<StagingSource, PreflightFailure> {
    let backup_path = journal
        .and_then(|journal| {
            journal.mutations.iter().find(|mutation| {
                mutation.path_identity_key == target.path_identity_key
                    && mutation
                        .previous_sha256
                        .as_deref()
                        .is_some_and(|hash| hash.eq_ignore_ascii_case(&target.sha256))
            })
        })
        .and_then(|mutation| mutation.backup_path.clone())
        .ok_or_else(|| PreflightFailure {
            error: Box::new(product_error(
                ProductErrorCode::RecoveryUnavailable,
                "lifecycle.recovery_unavailable",
                Some(generation.operation_id.as_str()),
                Some(OperationPhase::Preflight),
                false,
                RecoveryAction::NoAction,
            )),
            conflict: None,
            report: None,
        })?;
    Ok(StagingSource::RecoveryBackup {
        generation_id: generation.generation_id.clone(),
        backup_path,
    })
}

fn rebase_manifest(
    previous: Option<&InstallationManifest>,
    installation_id: &str,
    generation: u64,
    now_ms: u64,
) -> Result<InstallationManifest, StoreError> {
    let mut records = previous.map_or_else(Vec::new, |manifest| manifest.records.clone());
    for record in &mut records {
        record.try_update(|payload| {
            payload.manifest_generation = generation;
            payload.updated_at_ms = now_ms.max(payload.updated_at_ms);
        })?;
    }
    let claims = previous.map_or_else(Vec::new, |manifest| manifest.ledger.claims.clone());
    let ledger = InstallationClaimsLedger::new(InstallationClaimsLedgerPayload {
        installation_id: installation_id.to_owned(),
        manifest_generation: generation,
        updated_at_ms: now_ms,
        claims,
    })?;
    InstallationManifest::new(records, ledger).map_err(StoreError::from)
}

fn product_error(
    code: ProductErrorCode,
    message_key: &str,
    operation_id: Option<&str>,
    phase: Option<OperationPhase>,
    retryable: bool,
    recovery_action: RecoveryAction,
) -> ProductError {
    ProductError::new(ProductErrorPayload {
        code,
        message_key: message_key.to_owned(),
        operation_id: operation_id.map(str::to_owned),
        phase,
        retryable,
        recovery_action,
        safe_details: BTreeMap::new(),
    })
    .expect("runtime product errors are statically valid")
}

fn conflict_code(conflict: &ConflictReport) -> ProductErrorCode {
    if conflict
        .conflicts
        .iter()
        .any(|conflict| conflict.reason == ConflictReason::ExternalModification)
    {
        ProductErrorCode::ExternalModification
    } else {
        ProductErrorCode::ConflictDetected
    }
}

fn store_error_code(error: &StoreError) -> ProductErrorCode {
    match error {
        StoreError::IdempotencyConflict => ProductErrorCode::IdempotencyConflict,
        StoreError::InstallationBusy => ProductErrorCode::InstallationBusy,
        StoreError::LostLease => ProductErrorCode::LostOperationLease,
        StoreError::StaleRevision => ProductErrorCode::StaleOperationRevision,
        StoreError::StaleJournal => ProductErrorCode::StaleOperationRevision,
        StoreError::SequenceExhausted => ProductErrorCode::RecoveryUnavailable,
        StoreError::ManifestClaimChanged(error) => filesystem_error_code(error),
        StoreError::Injected(_) => ProductErrorCode::RecoveryRequired,
        _ => ProductErrorCode::Internal,
    }
}

fn filesystem_error_code(error: &FilesystemBoundaryError) -> ProductErrorCode {
    match error {
        FilesystemBoundaryError::RootIdentityChanged | FilesystemBoundaryError::UnsafeAlias => {
            ProductErrorCode::PathEscapedRoot
        }
        FilesystemBoundaryError::ObservationChanged => ProductErrorCode::ExternalModification,
        FilesystemBoundaryError::LostLease => ProductErrorCode::LostOperationLease,
        FilesystemBoundaryError::StaleJournal => ProductErrorCode::StaleOperationRevision,
        FilesystemBoundaryError::VerificationFailed => ProductErrorCode::VerificationFailed,
        FilesystemBoundaryError::Io => ProductErrorCode::Internal,
    }
}

fn preflight_invalid(
    request: &OperationRequest,
    report: Option<PreflightReport>,
) -> PreflightFailure {
    PreflightFailure {
        error: Box::new(product_error(
            ProductErrorCode::InvalidRequest,
            "lifecycle.invalid_request",
            Some(request.operation_id()),
            Some(OperationPhase::Preflight),
            false,
            RecoveryAction::NoAction,
        )),
        conflict: None,
        report: report.map(Box::new),
    }
}

fn preflight_internal(
    request: &OperationRequest,
    report: Option<PreflightReport>,
) -> PreflightFailure {
    PreflightFailure {
        error: Box::new(product_error(
            ProductErrorCode::Internal,
            "lifecycle.preflight_failed",
            Some(request.operation_id()),
            Some(OperationPhase::Preflight),
            false,
            RecoveryAction::NoAction,
        )),
        conflict: None,
        report: report.map(Box::new),
    }
}

fn preflight_maintenance_changed(
    request: &OperationRequest,
    report: Option<PreflightReport>,
) -> PreflightFailure {
    PreflightFailure {
        error: Box::new(product_error(
            ProductErrorCode::ExternalModification,
            "lifecycle.maintenance_state_changed",
            Some(request.operation_id()),
            Some(OperationPhase::Preflight),
            true,
            RecoveryAction::Retry,
        )),
        conflict: None,
        report: report.map(Box::new),
    }
}

fn preflight_filesystem_error(
    request: &OperationRequest,
    error: FilesystemBoundaryError,
    report: Option<PreflightReport>,
) -> PreflightFailure {
    PreflightFailure {
        error: Box::new(product_error(
            filesystem_error_code(&error),
            "lifecycle.preflight_blocked",
            Some(request.operation_id()),
            Some(OperationPhase::Preflight),
            false,
            RecoveryAction::ResolveConflict,
        )),
        conflict: None,
        report: report.map(Box::new),
    }
}

fn rejected_invalid(operation: Option<OperationRecord>, operation_id: &str) -> LifecycleOutcome {
    LifecycleOutcome::Rejected {
        operation: operation.map(Box::new),
        error: Box::new(product_error(
            ProductErrorCode::InvalidRequest,
            "lifecycle.invalid_request",
            Some(operation_id),
            Some(OperationPhase::Preflight),
            false,
            RecoveryAction::NoAction,
        )),
        conflict: None,
        preflight: None,
    }
}

fn recovery_blocked(
    operation: OperationRecord,
    journal: Option<LifecycleJournal>,
    code: ProductErrorCode,
) -> StartupRecoveryOutcome {
    StartupRecoveryOutcome::Blocked {
        error: Box::new(product_error(
            code,
            "lifecycle.recovery_unavailable",
            Some(operation.request.operation_id()),
            Some(operation.phase),
            false,
            RecoveryAction::NoAction,
        )),
        operation: Box::new(operation),
        journal: journal.map(Box::new),
    }
}

impl From<deltamod_product_contracts::SchemaError> for ExecutionFailure {
    fn from(error: deltamod_product_contracts::SchemaError) -> Self {
        Self::Store(StoreError::Schema(error))
    }
}
