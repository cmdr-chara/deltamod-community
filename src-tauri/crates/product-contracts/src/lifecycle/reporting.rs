use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictReason {
    DifferentContent,
    ExternalModification,
    UnknownExistingFile,
    UnreadableEntry,
    NonRegularEntry,
    AliasedEntry,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileConflict {
    pub path: ValidatedRelativePath,
    pub path_identity_key: String,
    pub reason: ConflictReason,
    #[serde(default)]
    pub expected_sha256: Option<String>,
    #[serde(default)]
    pub actual_sha256: Option<String>,
    #[serde(default)]
    pub proposed_sha256: Option<String>,
    pub existing_owners: BTreeSet<String>,
    pub requesting_owner: String,
}

impl FileConflict {
    fn validate(&self) -> Result<(), SchemaError> {
        if !valid_identity_key(&self.path_identity_key)
            || !valid_id(&self.requesting_owner, 256)
            || self
                .existing_owners
                .iter()
                .any(|owner| !valid_id(owner, 256))
            || [
                &self.expected_sha256,
                &self.actual_sha256,
                &self.proposed_sha256,
            ]
            .into_iter()
            .flatten()
            .any(|hash| !valid_sha256(hash))
        {
            Err(SchemaError::InvalidDocument("file conflict"))
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConflictReportPayload {
    pub installation_id: String,
    pub conflicts: Vec<FileConflict>,
}

pub type ConflictReport = ValidatedContract<ConflictReportPayload>;

impl crate::schema::private::Sealed for ConflictReportPayload {}
impl ValidatedContract<ConflictReportPayload> {
    #[must_use]
    pub fn blocking(&self) -> bool {
        !self.conflicts.is_empty()
    }
}

impl ContractPayload for ConflictReportPayload {
    const KIND: ContractKind = ContractKind::ConflictReport;
    const VERSION: u32 = PRODUCT_SCHEMA_VERSION;

    fn validate(&self) -> Result<(), SchemaError> {
        if !valid_id(&self.installation_id, 256) || self.conflicts.is_empty() {
            return Err(SchemaError::InvalidDocument("conflict report"));
        }
        self.conflicts.iter().try_for_each(FileConflict::validate)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationState {
    Healthy,
    MissingFiles,
    ExternalChanges,
    HashMismatch,
    Incomplete,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VerificationIssue {
    pub path: ValidatedRelativePath,
    pub code: String,
    #[serde(default)]
    pub expected_sha256: Option<String>,
    #[serde(default)]
    pub actual_sha256: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VerificationResultPayload {
    pub installation_id: String,
    #[serde(default)]
    pub mod_instance_id: Option<String>,
    pub state: VerificationState,
    pub checked_files: u64,
    pub issues: Vec<VerificationIssue>,
    pub verified_at_ms: u64,
}

pub type VerificationResult = ValidatedContract<VerificationResultPayload>;

impl crate::schema::private::Sealed for VerificationResultPayload {}
impl ContractPayload for VerificationResultPayload {
    const KIND: ContractKind = ContractKind::VerificationResult;
    const VERSION: u32 = PRODUCT_SCHEMA_VERSION;

    fn validate(&self) -> Result<(), SchemaError> {
        if !valid_id(&self.installation_id, 256)
            || self
                .mod_instance_id
                .as_deref()
                .is_some_and(|id| !valid_id(id, 256))
            || (self.state == VerificationState::Healthy && !self.issues.is_empty())
            || (self.state != VerificationState::Healthy && self.issues.is_empty())
            || self.issues.iter().any(|issue| {
                !valid_id(&issue.code, 128)
                    || issue
                        .expected_sha256
                        .as_deref()
                        .is_some_and(|hash| !valid_sha256(hash))
                    || issue
                        .actual_sha256
                        .as_deref()
                        .is_some_and(|hash| !valid_sha256(hash))
            })
        {
            Err(SchemaError::InvalidDocument("verification result"))
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GameHealthState {
    Healthy,
    ModifiedAsExpected,
    ExternalChangesDetected,
    MissingFiles,
    ConflictingOwnership,
    InterruptedOperation,
    RepairAvailable,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GameHealthReportPayload {
    pub installation_id: String,
    pub state: GameHealthState,
    pub lifecycle_owned_files: u64,
    pub unknown_modified_files: u64,
    pub interrupted_operations: Vec<String>,
    pub checked_at_ms: u64,
}

pub type GameHealthReport = ValidatedContract<GameHealthReportPayload>;

impl crate::schema::private::Sealed for GameHealthReportPayload {}
impl ValidatedContract<GameHealthReportPayload> {
    #[must_use]
    pub fn repair_available(&self) -> bool {
        self.state == GameHealthState::RepairAvailable
    }
}

impl ContractPayload for GameHealthReportPayload {
    const KIND: ContractKind = ContractKind::GameHealthReport;
    const VERSION: u32 = PRODUCT_SCHEMA_VERSION;

    fn validate(&self) -> Result<(), SchemaError> {
        if !valid_id(&self.installation_id, 256)
            || self
                .interrupted_operations
                .iter()
                .any(|id| !valid_id(id, 128))
            || (self.state == GameHealthState::Healthy
                && (self.unknown_modified_files != 0 || !self.interrupted_operations.is_empty()))
        {
            Err(SchemaError::InvalidDocument("game health report"))
        } else {
            Ok(())
        }
    }
}
