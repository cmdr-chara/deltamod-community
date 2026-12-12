use crate::{
    valid_id, valid_sha256, InstallFilePlan, LifecycleWorkspace, ReleaseARuntime, StagingSource,
    StoreError,
};
use deltamod_product_contracts::{
    GameHealthReport, GameHealthReportPayload, GameHealthState, InstalledModRecord,
    JournalDisposition, LifecycleJournal, LifecycleOperationKind, ObservationSnapshot,
    ObservedFileState, OperationPhase, OperationProgress, OperationProgressPayload,
    OperationRecord, OperationRequest, ProductError, ProductErrorCode, ProductErrorPayload,
    ProviderArtifactKind, ProviderRef, RecoveryAction, ValidatedRelativePath, VerificationIssue,
    VerificationResult, VerificationResultPayload, VerificationState,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};
use thiserror::Error;

mod verification;

const ISSUE_MISSING_FILE: &str = "missing_file";
const ISSUE_HASH_MISMATCH: &str = "hash_mismatch";
const ISSUE_EXTERNAL_CHANGE: &str = "external_change";
const ISSUE_OWNERSHIP_CONFLICT: &str = "ownership_conflict";
const ISSUE_MANIFEST_CHANGED: &str = "manifest_changed";
const ISSUE_OPERATION_INTERRUPTED: &str = "operation_interrupted";

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum MaintenanceInputError {
    #[error("invalid installation identity")]
    InvalidInstallationId,
    #[error("invalid installed mod instance identity")]
    InvalidModInstanceId,
}

/// Read-only verification scope. Game health is always installation-wide;
/// `mod_instance_id` only narrows the accompanying verification result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerificationScope {
    installation_id: String,
    mod_instance_id: Option<String>,
}

impl VerificationScope {
    pub fn new(
        installation_id: impl Into<String>,
        mod_instance_id: Option<String>,
    ) -> Result<Self, MaintenanceInputError> {
        let installation_id = installation_id.into();
        if !valid_id(&installation_id, 256) {
            return Err(MaintenanceInputError::InvalidInstallationId);
        }
        if mod_instance_id
            .as_deref()
            .is_some_and(|instance_id| !valid_id(instance_id, 256))
        {
            return Err(MaintenanceInputError::InvalidModInstanceId);
        }
        Ok(Self {
            installation_id,
            mod_instance_id,
        })
    }

    #[must_use]
    pub fn installation_id(&self) -> &str {
        &self.installation_id
    }

    #[must_use]
    pub fn mod_instance_id(&self) -> Option<&str> {
        self.mod_instance_id.as_deref()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CachedArchiveSource {
    pub source_id: String,
    pub archive_sha256: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderArtifactSource {
    pub source_id: String,
    pub provider: ProviderRef,
    pub archive_sha256: Option<String>,
}

/// Read-only catalog queried in strict priority order. Implementations should
/// not download or mutate here; they report artifacts already resolved by an
/// integration layer.
pub trait RepairSourceCatalog {
    fn cached_archive(&self, expected_archive_sha256: &str) -> Option<CachedArchiveSource>;

    fn exact_provider_artifact(
        &self,
        expected_provider: &ProviderRef,
    ) -> Option<ProviderArtifactSource>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoRepairSources;

impl RepairSourceCatalog for NoRepairSources {
    fn cached_archive(&self, _expected_archive_sha256: &str) -> Option<CachedArchiveSource> {
        None
    }

    fn exact_provider_artifact(
        &self,
        _expected_provider: &ProviderRef,
    ) -> Option<ProviderArtifactSource> {
        None
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArchiveIdentityState {
    NotChecked,
    ExactCachedArchive,
    ExactProviderArtifact,
    SourceRequired,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchiveIdentityVerification {
    pub mod_instance_id: String,
    pub expected_archive_sha256: Option<String>,
    pub expected_provider: ProviderRef,
    pub state: ArchiveIdentityState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MaintenanceReport {
    pub manifest_generation: u64,
    pub verification: VerificationResult,
    pub health: GameHealthReport,
    pub archive_identities: Vec<ArchiveIdentityVerification>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MaintenanceFailure {
    pub error: ProductError,
    pub report: Option<Box<MaintenanceReport>>,
}

impl fmt::Display for MaintenanceFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "lifecycle maintenance failed: {}",
            self.error.code.as_str()
        )
    }
}

impl std::error::Error for MaintenanceFailure {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RepairSource {
    CachedArchive(CachedArchiveSource),
    ProviderArtifact(ProviderArtifactSource),
}

impl RepairSource {
    #[must_use]
    pub fn source_id(&self) -> &str {
        match self {
            Self::CachedArchive(source) => &source.source_id,
            Self::ProviderArtifact(source) => &source.source_id,
        }
    }

    pub(crate) fn staging_source(&self, source_path: &ValidatedRelativePath) -> StagingSource {
        StagingSource::ArtifactTree {
            source_id: self.source_id().to_owned(),
            source_path: source_path.clone(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidatedRepairPlan {
    request: OperationRequest,
    manifest_generation: u64,
    source: RepairSource,
    files: Vec<InstallFilePlan>,
    report: MaintenanceReport,
}

impl ValidatedRepairPlan {
    #[must_use]
    pub fn request(&self) -> &OperationRequest {
        &self.request
    }

    #[must_use]
    pub const fn manifest_generation(&self) -> u64 {
        self.manifest_generation
    }

    #[must_use]
    pub fn source(&self) -> &RepairSource {
        &self.source
    }

    #[must_use]
    pub fn files(&self) -> &[InstallFilePlan] {
        &self.files
    }

    #[must_use]
    pub fn report(&self) -> &MaintenanceReport {
        &self.report
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RepairPlanDisposition {
    NotNeeded(Box<MaintenanceReport>),
    Ready(Box<ValidatedRepairPlan>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LifecycleOperationStatus {
    pub operation: OperationRecord,
    pub progress: OperationProgress,
    pub recovery_disposition: Option<JournalDisposition>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum FindingKind {
    Healthy,
    Missing,
    HashMismatch,
    ExternalChange,
    OwnershipConflict,
    Incomplete,
}

#[derive(Clone, Debug)]
struct FileFinding {
    kind: FindingKind,
    issue: Option<VerificationIssue>,
}

fn classify_observation(
    observation: &ObservationSnapshot,
    root: &deltamod_product_contracts::RootIdentity,
    claim: &deltamod_product_contracts::FileClaim,
) -> FileFinding {
    let trusted_binding = observation.validate().is_ok()
        && &observation.root_identity == root
        && observation.path == claim.path
        && observation.path_identity_key == claim.path_identity_key;
    if !trusted_binding {
        return FileFinding {
            kind: FindingKind::ExternalChange,
            issue: Some(VerificationIssue {
                path: claim.path.clone(),
                code: ISSUE_EXTERNAL_CHANGE.into(),
                expected_sha256: Some(claim.sha256.clone()),
                actual_sha256: None,
            }),
        };
    }
    match &observation.state {
        ObservedFileState::Missing => FileFinding {
            kind: FindingKind::Missing,
            issue: Some(VerificationIssue {
                path: claim.path.clone(),
                code: ISSUE_MISSING_FILE.into(),
                expected_sha256: Some(claim.sha256.clone()),
                actual_sha256: None,
            }),
        },
        ObservedFileState::Regular {
            sha256,
            link_count: 1,
            ..
        } if sha256.eq_ignore_ascii_case(&claim.sha256) => FileFinding {
            kind: FindingKind::Healthy,
            issue: None,
        },
        ObservedFileState::Regular {
            sha256,
            link_count: 1,
            ..
        } => FileFinding {
            kind: FindingKind::HashMismatch,
            issue: Some(VerificationIssue {
                path: claim.path.clone(),
                code: ISSUE_HASH_MISMATCH.into(),
                expected_sha256: Some(claim.sha256.clone()),
                actual_sha256: Some(sha256.clone()),
            }),
        },
        ObservedFileState::Regular { sha256, .. } => FileFinding {
            kind: FindingKind::ExternalChange,
            issue: Some(VerificationIssue {
                path: claim.path.clone(),
                code: ISSUE_EXTERNAL_CHANGE.into(),
                expected_sha256: Some(claim.sha256.clone()),
                actual_sha256: Some(sha256.clone()),
            }),
        },
        ObservedFileState::NonRegular | ObservedFileState::Unreadable => FileFinding {
            kind: FindingKind::ExternalChange,
            issue: Some(VerificationIssue {
                path: claim.path.clone(),
                code: ISSUE_EXTERNAL_CHANGE.into(),
                expected_sha256: Some(claim.sha256.clone()),
                actual_sha256: None,
            }),
        },
    }
}

fn resolve_exact_source(
    record: &InstalledModRecord,
    sources: &dyn RepairSourceCatalog,
) -> Option<RepairSource> {
    if let Some(expected_hash) = record.archive_sha256.as_deref() {
        if let Some(source) = sources.cached_archive(expected_hash) {
            if valid_id(&source.source_id, 256)
                && valid_sha256(&source.archive_sha256)
                && source.archive_sha256.eq_ignore_ascii_case(expected_hash)
            {
                return Some(RepairSource::CachedArchive(source));
            }
        }
    }
    let source = sources.exact_provider_artifact(&record.provider)?;
    if !valid_id(&source.source_id, 256)
        || !exact_provider_artifact_identity(&source.provider, &record.provider)
        || source
            .archive_sha256
            .as_deref()
            .is_some_and(|hash| !valid_sha256(hash))
        || record.archive_sha256.as_deref().is_some_and(|expected| {
            source
                .archive_sha256
                .as_deref()
                .is_none_or(|actual| !actual.eq_ignore_ascii_case(expected))
        })
    {
        return None;
    }
    Some(RepairSource::ProviderArtifact(source))
}

/// Compares the immutable provider resource/artifact/version tuple and ignores
/// canonical URLs, which are navigation metadata rather than artifact identity.
#[must_use]
pub fn exact_provider_artifact_identity(left: &ProviderRef, right: &ProviderRef) -> bool {
    let pinned = left.artifact_kind() != ProviderArtifactKind::Unknown
        && (left.artifact_id().is_some() || left.version_id().is_some())
        && right.artifact_kind() != ProviderArtifactKind::Unknown
        && (right.artifact_id().is_some() || right.version_id().is_some());
    pinned && same_provider_artifact_tuple(left, right)
}

fn same_provider_artifact_tuple(left: &ProviderRef, right: &ProviderRef) -> bool {
    left.provider_id() == right.provider_id()
        && left.item_kind() == right.item_kind()
        && left.resource_id() == right.resource_id()
        && left.scope() == right.scope()
        && left.artifact_id() == right.artifact_id()
        && left.artifact_kind() == right.artifact_kind()
        && left.version_id() == right.version_id()
}

fn optional_hash_eq(left: Option<&str>, right: Option<&str>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.eq_ignore_ascii_case(right),
        (None, None) => true,
        _ => false,
    }
}

fn progress_counts(
    operation: &OperationRecord,
    journal: Option<&LifecycleJournal>,
) -> (u64, Option<u64>, Option<String>) {
    let Some(journal) = journal else {
        return (0, operation.state.terminal().then_some(0), None);
    };
    let total = u64::try_from(journal.mutations.len()).unwrap_or(u64::MAX);
    let completed = if operation.state.terminal() {
        total
    } else {
        u64::try_from(
            journal
                .mutations
                .iter()
                .filter(|mutation| {
                    matches!(
                        mutation.checkpoint,
                        deltamod_product_contracts::MutationCheckpoint::OutputVerified
                            | deltamod_product_contracts::MutationCheckpoint::NoEffect
                            | deltamod_product_contracts::MutationCheckpoint::RolledBack
                    )
                })
                .count(),
        )
        .unwrap_or(u64::MAX)
    };
    let current_item = journal
        .mutations
        .iter()
        .find(|mutation| {
            !matches!(
                mutation.checkpoint,
                deltamod_product_contracts::MutationCheckpoint::OutputVerified
                    | deltamod_product_contracts::MutationCheckpoint::NoEffect
                    | deltamod_product_contracts::MutationCheckpoint::RolledBack
            )
        })
        .map(|mutation| mutation.path.as_str())
        .filter(|path| path.len() <= 512)
        .map(str::to_owned);
    (completed, Some(total), current_item)
}

fn maintenance_invalid(operation_id: Option<&str>) -> MaintenanceFailure {
    maintenance_failure(
        ProductErrorCode::InvalidRequest,
        "lifecycle.invalid_request",
        operation_id,
        Some(OperationPhase::Preflight),
        false,
        RecoveryAction::NoAction,
        BTreeMap::new(),
        None,
    )
}

fn maintenance_internal(operation_id: Option<&str>) -> MaintenanceFailure {
    maintenance_failure(
        ProductErrorCode::Internal,
        "lifecycle.maintenance_failed",
        operation_id,
        None,
        false,
        RecoveryAction::NoAction,
        BTreeMap::new(),
        None,
    )
}

fn maintenance_store_failure(error: StoreError, operation_id: Option<&str>) -> MaintenanceFailure {
    let code = match error {
        StoreError::IdempotencyConflict => ProductErrorCode::IdempotencyConflict,
        StoreError::InstallationBusy => ProductErrorCode::InstallationBusy,
        StoreError::LostLease => ProductErrorCode::LostOperationLease,
        StoreError::StaleRevision | StoreError::StaleJournal => {
            ProductErrorCode::StaleOperationRevision
        }
        StoreError::SequenceExhausted => ProductErrorCode::RecoveryUnavailable,
        StoreError::ManifestClaimChanged(ref boundary) => filesystem_error_code(boundary),
        _ => ProductErrorCode::Internal,
    };
    maintenance_failure(
        code,
        "lifecycle.maintenance_failed",
        operation_id,
        None,
        false,
        RecoveryAction::NoAction,
        BTreeMap::new(),
        None,
    )
}

fn filesystem_error_code(
    error: &deltamod_product_contracts::FilesystemBoundaryError,
) -> ProductErrorCode {
    use deltamod_product_contracts::FilesystemBoundaryError;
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

#[allow(clippy::too_many_arguments)]
fn maintenance_failure(
    code: ProductErrorCode,
    message_key: &str,
    operation_id: Option<&str>,
    phase: Option<OperationPhase>,
    retryable: bool,
    recovery_action: RecoveryAction,
    safe_details: BTreeMap<String, String>,
    report: Option<MaintenanceReport>,
) -> MaintenanceFailure {
    let error = ProductError::new(ProductErrorPayload {
        code,
        message_key: message_key.into(),
        operation_id: operation_id.map(str::to_owned),
        phase,
        retryable,
        recovery_action,
        safe_details,
    })
    .expect("maintenance product errors are statically valid");
    MaintenanceFailure {
        error,
        report: report.map(Box::new),
    }
}
