use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalDisposition {
    RollBack,
    FinalizeVerifiedCommit,
    Complete,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MutationAction {
    Create,
    Replace,
    Delete,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MutationCheckpoint {
    Planned,
    Staged,
    BackupVerified,
    Applied,
    OutputVerified,
    /// Recovery proved that the destination effect never started. Any staged
    /// artifact remains cleanup-only and no backup is required.
    NoEffect,
    RolledBack,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManifestCommitState {
    NotStarted,
    TemporaryWritten,
    Published,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RootIdentity {
    pub canonical_path_sha256: String,
    pub volume_id: String,
    pub file_id: String,
}

impl RootIdentity {
    pub fn validate(&self) -> Result<(), SchemaError> {
        if valid_sha256(&self.canonical_path_sha256)
            && valid_id(&self.volume_id, 256)
            && valid_id(&self.file_id, 256)
        {
            Ok(())
        } else {
            Err(SchemaError::InvalidDocument("root identity"))
        }
    }

    #[must_use]
    pub fn same_filesystem_object(&self, other: &Self) -> bool {
        self.volume_id == other.volume_id && self.file_id == other.file_id
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JournalMutation {
    pub index: u32,
    pub path: ValidatedRelativePath,
    pub path_identity_key: String,
    pub action: MutationAction,
    pub checkpoint: MutationCheckpoint,
    #[serde(default)]
    pub previous_sha256: Option<String>,
    #[serde(default)]
    pub expected_sha256: Option<String>,
    #[serde(default)]
    pub staging_path: Option<ValidatedRelativePath>,
    #[serde(default)]
    pub staging_sha256: Option<String>,
    #[serde(default)]
    pub backup_path: Option<ValidatedRelativePath>,
    #[serde(default)]
    pub backup_sha256: Option<String>,
}

impl JournalMutation {
    fn validate(&self) -> Result<(), SchemaError> {
        if !valid_identity_key(&self.path_identity_key)
            || self
                .previous_sha256
                .as_deref()
                .is_some_and(|hash| !valid_sha256(hash))
            || self
                .expected_sha256
                .as_deref()
                .is_some_and(|hash| !valid_sha256(hash))
            || self
                .staging_sha256
                .as_deref()
                .is_some_and(|hash| !valid_sha256(hash))
            || self
                .backup_sha256
                .as_deref()
                .is_some_and(|hash| !valid_sha256(hash))
        {
            return Err(SchemaError::InvalidDocument("journal mutation"));
        }
        let shape_is_valid = match self.action {
            MutationAction::Create => {
                self.previous_sha256.is_none()
                    && self.expected_sha256.is_some()
                    && self.staging_path.is_some()
                    && self.backup_path.is_none()
            }
            MutationAction::Replace => {
                self.previous_sha256.is_some()
                    && self.expected_sha256.is_some()
                    && self.staging_path.is_some()
                    && self.backup_path.is_some()
            }
            MutationAction::Delete => {
                self.previous_sha256.is_some()
                    && self.expected_sha256.is_none()
                    && self.staging_path.is_none()
                    && self.backup_path.is_some()
            }
        };
        if !shape_is_valid {
            return Err(SchemaError::InvalidDocument("journal mutation shape"));
        }
        let checkpoint_is_valid = match self.action {
            MutationAction::Create => {
                !matches!(self.checkpoint, MutationCheckpoint::BackupVerified)
            }
            MutationAction::Replace => true,
            MutationAction::Delete => !matches!(self.checkpoint, MutationCheckpoint::Staged),
        };
        if !checkpoint_is_valid {
            return Err(SchemaError::InvalidDocument("journal action checkpoint"));
        }
        let needs_staged_hash = match self.action {
            MutationAction::Create => self.checkpoint != MutationCheckpoint::Planned,
            MutationAction::Replace => !matches!(self.checkpoint, MutationCheckpoint::Planned),
            MutationAction::Delete => false,
        };
        let needs_backup_hash = match self.action {
            MutationAction::Create => false,
            MutationAction::Replace => matches!(
                self.checkpoint,
                MutationCheckpoint::BackupVerified
                    | MutationCheckpoint::Applied
                    | MutationCheckpoint::OutputVerified
                    | MutationCheckpoint::RolledBack
            ),
            MutationAction::Delete => self.checkpoint != MutationCheckpoint::Planned,
        };
        let staged_hash_presence_is_valid = if self.checkpoint == MutationCheckpoint::NoEffect {
            self.action != MutationAction::Delete || self.staging_sha256.is_none()
        } else {
            needs_staged_hash == self.staging_sha256.is_some()
        };
        let backup_hash_presence_is_valid = if self.checkpoint == MutationCheckpoint::NoEffect {
            self.backup_sha256.is_none()
        } else {
            needs_backup_hash == self.backup_sha256.is_some()
        };
        if !staged_hash_presence_is_valid
            || !backup_hash_presence_is_valid
            || self
                .staging_sha256
                .as_deref()
                .zip(self.expected_sha256.as_deref())
                .is_some_and(|(actual, expected)| !actual.eq_ignore_ascii_case(expected))
            || self
                .backup_sha256
                .as_deref()
                .zip(self.previous_sha256.as_deref())
                .is_some_and(|(actual, expected)| !actual.eq_ignore_ascii_case(expected))
        {
            return Err(SchemaError::InvalidDocument("journal mutation checkpoint"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LifecycleJournalPayload {
    /// Monotonic state/checkpoint sequence. Lease-only recovery rebinds keep
    /// this value and compare-and-swap the complete journal fingerprint.
    pub journal_sequence: u64,
    pub operation_id: String,
    pub idempotency_key: String,
    pub request_fingerprint: String,
    pub lease_id: String,
    pub operation_revision: u64,
    pub fencing_token: u64,
    pub installation_id: String,
    pub operation: LifecycleOperationKind,
    pub phase: OperationPhase,
    pub transaction_root: RootIdentity,
    pub staging_root: RootIdentity,
    pub backup_root: RootIdentity,
    pub recovery_generation_id: String,
    pub recovery_chain_sha256: String,
    pub manifest_generation_before: u64,
    pub manifest_generation_after: u64,
    pub manifest_commit_state: ManifestCommitState,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
    pub mutations: Vec<JournalMutation>,
    pub recovery_attempts: u32,
    pub pinned: bool,
}

pub type LifecycleJournal = ValidatedContract<LifecycleJournalPayload>;

impl crate::schema::private::Sealed for LifecycleJournalPayload {}

impl LifecycleJournalPayload {
    fn required_sequence_headroom(&self) -> Result<u64, SchemaError> {
        if self.phase == OperationPhase::Complete {
            return Ok(0);
        }

        let terminalization_steps = if self.phase == OperationPhase::CleaningUp {
            1_u64
        } else {
            2_u64
        };
        let can_finalize_verified_commit = self.phase != OperationPhase::RollingBack
            && (self.manifest_commit_state == ManifestCommitState::Published
                || self
                    .mutations
                    .iter()
                    .all(|mutation| mutation.checkpoint == MutationCheckpoint::OutputVerified));
        if can_finalize_verified_commit {
            let commit_phase_entry_steps = u64::from(self.phase == OperationPhase::Verifying);
            let manifest_steps = match self.manifest_commit_state {
                ManifestCommitState::NotStarted => 2_u64,
                ManifestCommitState::TemporaryWritten => 1_u64,
                ManifestCommitState::Published => 0_u64,
            };
            return terminalization_steps
                .checked_add(commit_phase_entry_steps)
                .and_then(|steps| steps.checked_add(manifest_steps))
                .ok_or(SchemaError::InvalidDocument("journal recovery headroom"));
        }

        self.mutations
            .iter()
            .try_fold(terminalization_steps, |steps, mutation| {
                let mutation_steps = match (mutation.action, mutation.checkpoint) {
                    (_, MutationCheckpoint::Planned)
                    | (MutationAction::Replace, MutationCheckpoint::Staged)
                    | (_, MutationCheckpoint::Applied | MutationCheckpoint::OutputVerified) => 1,
                    (MutationAction::Create, MutationCheckpoint::Staged)
                    | (
                        MutationAction::Replace | MutationAction::Delete,
                        MutationCheckpoint::BackupVerified,
                    ) => 2,
                    (_, MutationCheckpoint::NoEffect | MutationCheckpoint::RolledBack) => 0,
                    _ => return Err(SchemaError::InvalidDocument("journal recovery headroom")),
                };
                steps
                    .checked_add(mutation_steps)
                    .ok_or(SchemaError::InvalidDocument("journal recovery headroom"))
            })
    }
}

impl ValidatedContract<LifecycleJournalPayload> {
    pub fn next_recovery_chain_sha256(&self, next_lease_id: &str) -> Result<String, SchemaError> {
        if !valid_id(next_lease_id, 128) {
            return Err(SchemaError::InvalidDocument("recovery lease identity"));
        }
        Ok(recovery_chain_sha256(
            &self.recovery_chain_sha256,
            next_lease_id,
        ))
    }

    pub fn canonical_fingerprint(&self) -> Result<String, SchemaError> {
        let encoded = serde_json::to_vec(self).map_err(|_| SchemaError::Malformed)?;
        Ok(Sha256::digest(encoded)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect())
    }

    #[must_use]
    pub fn recovery_disposition(&self) -> JournalDisposition {
        if self.phase == OperationPhase::Complete {
            return JournalDisposition::Complete;
        }
        if self.phase == OperationPhase::RollingBack {
            return JournalDisposition::RollBack;
        }
        if self.manifest_commit_state == ManifestCommitState::Published
            || self
                .mutations
                .iter()
                .all(|mutation| mutation.checkpoint == MutationCheckpoint::OutputVerified)
        {
            JournalDisposition::FinalizeVerifiedCommit
        } else {
            JournalDisposition::RollBack
        }
    }
}

impl ContractPayload for LifecycleJournalPayload {
    const KIND: ContractKind = ContractKind::LifecycleJournal;
    const VERSION: u32 = PRODUCT_SCHEMA_VERSION;

    fn validate(&self) -> Result<(), SchemaError> {
        if self.journal_sequence == 0
            || !valid_id(&self.operation_id, 128)
            || !valid_id(&self.idempotency_key, 128)
            || !valid_sha256(&self.request_fingerprint)
            || !valid_id(&self.lease_id, 128)
            || self.operation_revision == 0
            || self.fencing_token == 0
            || !valid_id(&self.installation_id, 256)
            || !valid_id(&self.recovery_generation_id, 128)
            || !valid_sha256(&self.recovery_chain_sha256)
            || self.manifest_generation_before.checked_add(1)
                != Some(self.manifest_generation_after)
            || self.updated_at_ms < self.started_at_ms
            || self.mutations.is_empty()
        {
            return Err(SchemaError::InvalidDocument("lifecycle journal"));
        }
        self.transaction_root.validate()?;
        self.staging_root.validate()?;
        self.backup_root.validate()?;
        if self
            .transaction_root
            .same_filesystem_object(&self.staging_root)
            || self
                .transaction_root
                .same_filesystem_object(&self.backup_root)
            || self.staging_root.same_filesystem_object(&self.backup_root)
            || self
                .transaction_root
                .canonical_path_sha256
                .eq_ignore_ascii_case(&self.staging_root.canonical_path_sha256)
            || self
                .transaction_root
                .canonical_path_sha256
                .eq_ignore_ascii_case(&self.backup_root.canonical_path_sha256)
            || self
                .staging_root
                .canonical_path_sha256
                .eq_ignore_ascii_case(&self.backup_root.canonical_path_sha256)
        {
            return Err(SchemaError::InvalidDocument(
                "journal roots must be distinct",
            ));
        }
        let mut identities = BTreeSet::new();
        for (expected_index, mutation) in self.mutations.iter().enumerate() {
            mutation.validate()?;
            if mutation.index != u32::try_from(expected_index).unwrap_or(u32::MAX)
                || !identities.insert(&mutation.path_identity_key)
            {
                return Err(SchemaError::InvalidDocument("journal mutation ordering"));
            }
        }
        let all_planned = self
            .mutations
            .iter()
            .all(|mutation| mutation.checkpoint == MutationCheckpoint::Planned);
        let all_output_verified = self
            .mutations
            .iter()
            .all(|mutation| mutation.checkpoint == MutationCheckpoint::OutputVerified);
        let all_reverted = self.mutations.iter().all(|mutation| {
            matches!(
                mutation.checkpoint,
                MutationCheckpoint::NoEffect | MutationCheckpoint::RolledBack
            )
        });
        let staging_progress_is_valid = self.mutations.iter().all(|mutation| {
            matches!(
                (mutation.action, mutation.checkpoint),
                (_, MutationCheckpoint::Planned)
                    | (
                        MutationAction::Create | MutationAction::Replace,
                        MutationCheckpoint::Staged
                    )
            )
        });
        let backup_progress_is_valid = self.mutations.iter().all(|mutation| {
            matches!(
                (mutation.action, mutation.checkpoint),
                (_, MutationCheckpoint::Planned)
                    | (
                        MutationAction::Create | MutationAction::Replace,
                        MutationCheckpoint::Staged
                    )
                    | (
                        MutationAction::Replace | MutationAction::Delete,
                        MutationCheckpoint::BackupVerified
                    )
            )
        });
        let applying_progress_is_valid = self.mutations.iter().all(|mutation| {
            matches!(
                mutation.checkpoint,
                MutationCheckpoint::Planned
                    | MutationCheckpoint::Staged
                    | MutationCheckpoint::BackupVerified
                    | MutationCheckpoint::Applied
            )
        });
        let verifying_progress_is_valid = self.mutations.iter().all(|mutation| {
            matches!(
                mutation.checkpoint,
                MutationCheckpoint::Applied | MutationCheckpoint::OutputVerified
            )
        });
        let committed =
            all_output_verified && self.manifest_commit_state == ManifestCommitState::Published;
        let rolled_back =
            all_reverted && self.manifest_commit_state == ManifestCommitState::NotStarted;
        let phase_is_valid = match self.phase {
            OperationPhase::Preflight | OperationPhase::Downloading => {
                all_planned && self.manifest_commit_state == ManifestCommitState::NotStarted
            }
            OperationPhase::Staging => {
                staging_progress_is_valid
                    && self.manifest_commit_state == ManifestCommitState::NotStarted
            }
            OperationPhase::BackingUp => {
                backup_progress_is_valid
                    && self.manifest_commit_state == ManifestCommitState::NotStarted
            }
            OperationPhase::Applying => {
                applying_progress_is_valid
                    && self.manifest_commit_state == ManifestCommitState::NotStarted
            }
            OperationPhase::Verifying => {
                verifying_progress_is_valid
                    && self.manifest_commit_state == ManifestCommitState::NotStarted
            }
            OperationPhase::Committing => all_output_verified,
            OperationPhase::RollingBack => {
                self.manifest_commit_state != ManifestCommitState::Published
            }
            OperationPhase::CleaningUp | OperationPhase::Complete => committed || rolled_back,
        };
        if !phase_is_valid {
            return Err(SchemaError::InvalidDocument(
                "journal phase checkpoint matrix",
            ));
        }
        if self
            .journal_sequence
            .checked_add(self.required_sequence_headroom()?)
            .is_none()
        {
            return Err(SchemaError::InvalidDocument(
                "journal sequence recovery headroom",
            ));
        }
        Ok(())
    }
}

pub(super) fn journal_record_state_is_consistent(
    journal: &LifecycleJournal,
    record: &OperationRecord,
) -> bool {
    let rolled_back = journal.manifest_commit_state == ManifestCommitState::NotStarted
        && journal.mutations.iter().all(|mutation| {
            matches!(
                mutation.checkpoint,
                MutationCheckpoint::NoEffect | MutationCheckpoint::RolledBack
            )
        });
    match record.state {
        OperationState::Queued => false,
        OperationState::Running | OperationState::Cancelling => {
            record.phase == journal.phase && journal.phase != OperationPhase::Complete
        }
        OperationState::RecoveryRequired => {
            record.phase == journal.phase
                && matches!(
                    journal.phase,
                    OperationPhase::Committing
                        | OperationPhase::RollingBack
                        | OperationPhase::CleaningUp
                )
        }
        OperationState::Succeeded => {
            record.phase == OperationPhase::Complete
                && journal.phase == OperationPhase::Complete
                && journal.manifest_commit_state == ManifestCommitState::Published
        }
        OperationState::Failed | OperationState::Cancelled => {
            record.phase == OperationPhase::Complete
                && journal.phase == OperationPhase::Complete
                && rolled_back
        }
        OperationState::Recovered => {
            record.phase == OperationPhase::Complete && journal.phase == OperationPhase::Complete
        }
    }
}

pub fn validate_journal_binding(
    journal: &LifecycleJournal,
    record: &OperationRecord,
    lease: &OperationLease,
    now_ms: u64,
) -> Result<(), SchemaError> {
    journal.validate()?;
    record.validate()?;
    lease.validate()?;
    let request = &record.request;
    if !journal_record_state_is_consistent(journal, record)
        || journal.operation_id != request.operation_id()
        || journal.idempotency_key != request.idempotency_key()
        || !journal
            .request_fingerprint
            .eq_ignore_ascii_case(request.request_fingerprint())
        || journal.installation_id != request.intent().installation_id
        || journal.operation != request.intent().kind
        || journal.operation_revision != record.revision
        || journal.fencing_token != record.fencing_token
        || lease.lease_id != journal.lease_id
        || lease.operation_id != journal.operation_id
        || lease.installation_id != journal.installation_id
        || lease.fencing_token != journal.fencing_token
        || !lease.active_at(now_ms)
    {
        Err(SchemaError::InvalidDocument("journal operation binding"))
    } else {
        Ok(())
    }
}
