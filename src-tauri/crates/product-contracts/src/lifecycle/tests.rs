use super::*;

const H: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const H2: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn path() -> ValidatedRelativePath {
    ValidatedRelativePath::parse("mods/shared.dat").unwrap()
}

fn owned(owners: &[&str]) -> FileClaim {
    FileClaim {
        path: path(),
        path_identity_key: "mods/shared.dat".into(),
        sha256: H.into(),
        owners: owners.iter().map(|owner| (*owner).to_owned()).collect(),
    }
}

fn root() -> RootIdentity {
    crate::fixtures::root_identity("transaction")
}

fn observation(observed: ObservedFileState) -> ObservationSnapshot {
    ObservationSnapshot {
        root_identity: root(),
        path: path(),
        path_identity_key: "mods/shared.dat".into(),
        state: observed,
        observation_sequence: 1,
    }
}

fn proposed(hash: &str, observed: ObservedFileState) -> ProposedClaim {
    ProposedClaim {
        observation: observation(observed),
        sha256: hash.into(),
    }
}

fn regular(hash: &str) -> ObservedFileState {
    ObservedFileState::Regular {
        sha256: hash.into(),
        file_id: "file-1".into(),
        link_count: 1,
    }
}

#[test]
fn identical_content_can_be_co_owned() {
    let ClaimAnalysis::Ready(actions) = analyze_install_claims(
        "game",
        &root(),
        "mod-b",
        &[owned(&["mod-a"])],
        &[proposed(H, regular(H))],
    )
    .unwrap() else {
        panic!("expected ready plan");
    };
    let ClaimAction::AddOwner(claim) = &actions[0] else {
        panic!("expected co-ownership");
    };
    assert_eq!(
        claim.owners,
        BTreeSet::from(["mod-a".into(), "mod-b".into()])
    );
}

#[test]
fn blocking_conflict_exposes_no_executable_actions() {
    let result = analyze_install_claims(
        "game",
        &root(),
        "mod-b",
        &[owned(&["mod-a", "mod-b"])],
        &[proposed(H2, regular(H))],
    )
    .unwrap();
    assert!(matches!(result, ClaimAnalysis::Blocked(report) if report.blocking()));
}

#[test]
fn external_change_blocks_replace_coownership_and_uninstall() {
    let claim = owned(&["mod-a"]);
    let result = analyze_install_claims(
        "game",
        &root(),
        "mod-a",
        std::slice::from_ref(&claim),
        &[proposed(H2, regular(H2))],
    )
    .unwrap();
    assert!(matches!(result, ClaimAnalysis::Blocked(_)));
    assert!(matches!(
        plan_uninstall_claim("mod-a", &claim, &root(), observation(regular(H2))).unwrap(),
        UninstallAction::Blocked(_)
    ));
}

#[test]
fn hard_link_alias_is_a_blocking_conflict() {
    let claim = owned(&["mod-a"]);
    let result = analyze_install_claims(
        "game",
        &root(),
        "mod-a",
        &[claim],
        &[proposed(
            H2,
            ObservedFileState::Regular {
                sha256: H.into(),
                file_id: "file-1".into(),
                link_count: 2,
            },
        )],
    )
    .unwrap();
    assert!(matches!(
        result,
        ClaimAnalysis::Blocked(report)
            if report.conflicts[0].reason == ConflictReason::AliasedEntry
    ));
}

#[test]
fn uninstall_preserves_until_last_owner() {
    let shared = owned(&["mod-a", "mod-b"]);
    let UninstallAction::KeepForOtherOwners(remaining) =
        plan_uninstall_claim("mod-a", &shared, &root(), observation(regular(H))).unwrap()
    else {
        panic!("expected shared file to remain");
    };
    assert_eq!(remaining.owners, BTreeSet::from(["mod-b".into()]));
    assert!(matches!(
        plan_uninstall_claim("mod-b", &remaining, &root(), observation(regular(H))).unwrap(),
        UninstallAction::Delete { .. }
    ));
}

#[test]
fn installed_record_and_authoritative_ledger_must_share_one_generation() {
    let record = crate::fixtures::installed_mod_record();
    let mut ledger = crate::fixtures::claims_ledger();
    validate_installed_record_against_ledger(&record, &ledger).unwrap();
    ledger
        .try_update(|payload| payload.manifest_generation += 1)
        .unwrap();
    assert!(validate_installed_record_against_ledger(&record, &ledger).is_err());
}

#[test]
fn recovery_disposition_is_deterministic_at_every_checkpoint() {
    let checkpoints = [
        (MutationCheckpoint::Planned, JournalDisposition::RollBack),
        (MutationCheckpoint::Staged, JournalDisposition::RollBack),
        (
            MutationCheckpoint::BackupVerified,
            JournalDisposition::RollBack,
        ),
        (MutationCheckpoint::Applied, JournalDisposition::RollBack),
        (
            MutationCheckpoint::OutputVerified,
            JournalDisposition::FinalizeVerifiedCommit,
        ),
    ];
    for (checkpoint, expected) in checkpoints {
        let mut journal = crate::fixtures::lifecycle_journal();
        journal
            .try_update(|payload| {
                payload.phase = match checkpoint {
                    MutationCheckpoint::OutputVerified => OperationPhase::Committing,
                    MutationCheckpoint::Applied => OperationPhase::Verifying,
                    _ => OperationPhase::Applying,
                };
                payload.manifest_commit_state = ManifestCommitState::NotStarted;
                payload.mutations[0].checkpoint = checkpoint;
                payload.mutations[0].staging_sha256 =
                    (checkpoint != MutationCheckpoint::Planned).then(|| H2.into());
                payload.mutations[0].backup_sha256 = matches!(
                    checkpoint,
                    MutationCheckpoint::BackupVerified
                        | MutationCheckpoint::Applied
                        | MutationCheckpoint::OutputVerified
                        | MutationCheckpoint::RolledBack
                )
                .then(|| H.into());
            })
            .unwrap();
        journal.validate().unwrap();
        assert_eq!(journal.recovery_disposition(), expected, "{checkpoint:?}");
        assert_eq!(
            journal.recovery_disposition(),
            expected,
            "second recovery pass"
        );
    }
}

#[test]
fn durable_rollback_intent_never_reverses_into_commit() {
    for manifest_state in [
        ManifestCommitState::NotStarted,
        ManifestCommitState::TemporaryWritten,
    ] {
        let mut journal = crate::fixtures::lifecycle_journal();
        journal
            .try_update(|payload| {
                payload.phase = OperationPhase::RollingBack;
                payload.manifest_commit_state = manifest_state;
            })
            .unwrap();
        assert_eq!(journal.recovery_disposition(), JournalDisposition::RollBack);
    }
}

#[test]
fn journal_is_bound_to_the_exact_record_and_live_lease() {
    let journal = crate::fixtures::lifecycle_journal();
    let record = crate::fixtures::operation_record();
    let lease = crate::fixtures::operation_lease();
    validate_journal_binding(&journal, &record, &lease, 1_700_000_000_500).unwrap();

    let mut wrong_kind = journal.clone();
    wrong_kind
        .try_update(|payload| payload.operation = LifecycleOperationKind::Update)
        .unwrap();
    assert!(validate_journal_binding(&wrong_kind, &record, &lease, 1_700_000_000_500).is_err());

    let mut wrong_revision = journal.clone();
    wrong_revision
        .try_update(|payload| payload.operation_revision += 1)
        .unwrap();
    assert!(validate_journal_binding(&wrong_revision, &record, &lease, 1_700_000_000_500).is_err());

    let mut wrong_fence = journal.clone();
    wrong_fence
        .try_update(|payload| payload.fencing_token += 1)
        .unwrap();
    assert!(validate_journal_binding(&wrong_fence, &record, &lease, 1_700_000_000_500).is_err());

    let mut contradictory_phase = journal.clone();
    contradictory_phase
        .try_update(|payload| {
            payload.phase = OperationPhase::RollingBack;
            payload.manifest_commit_state = ManifestCommitState::TemporaryWritten;
        })
        .unwrap();
    assert!(
        validate_journal_binding(&contradictory_phase, &record, &lease, 1_700_000_000_500).is_err()
    );

    assert!(validate_journal_binding(&journal, &record, &lease, lease.expires_at_ms).is_err());
}

#[test]
fn contradictory_and_vacuous_journal_states_are_rejected() {
    let mut empty = crate::fixtures::lifecycle_journal().into_payload();
    empty.mutations.clear();
    assert!(LifecycleJournal::new(empty).is_err());

    let mut preflight_applied = crate::fixtures::lifecycle_journal().into_payload();
    preflight_applied.phase = OperationPhase::Preflight;
    preflight_applied.manifest_commit_state = ManifestCommitState::NotStarted;
    preflight_applied.mutations[0].checkpoint = MutationCheckpoint::Applied;
    assert!(LifecycleJournal::new(preflight_applied).is_err());

    let mut complete_temporary = crate::fixtures::lifecycle_journal().into_payload();
    complete_temporary.manifest_commit_state = ManifestCommitState::TemporaryWritten;
    assert!(LifecycleJournal::new(complete_temporary).is_err());

    let mut delete_staged = crate::fixtures::lifecycle_journal().into_payload();
    delete_staged.phase = OperationPhase::Staging;
    delete_staged.manifest_commit_state = ManifestCommitState::NotStarted;
    let mutation = &mut delete_staged.mutations[0];
    mutation.action = MutationAction::Delete;
    mutation.checkpoint = MutationCheckpoint::Staged;
    mutation.expected_sha256 = None;
    mutation.staging_path = None;
    mutation.staging_sha256 = None;
    assert!(LifecycleJournal::new(delete_staged).is_err());

    let mut create_backed_up = crate::fixtures::lifecycle_journal().into_payload();
    create_backed_up.phase = OperationPhase::BackingUp;
    create_backed_up.manifest_commit_state = ManifestCommitState::NotStarted;
    let mutation = &mut create_backed_up.mutations[0];
    mutation.action = MutationAction::Create;
    mutation.checkpoint = MutationCheckpoint::BackupVerified;
    mutation.previous_sha256 = None;
    mutation.backup_path = None;
    mutation.backup_sha256 = None;
    assert!(LifecycleJournal::new(create_backed_up).is_err());

    let mut overflow = crate::fixtures::lifecycle_journal().into_payload();
    overflow.manifest_generation_before = u64::MAX;
    overflow.manifest_generation_after = u64::MAX;
    assert!(LifecycleJournal::new(overflow).is_err());

    let mut aliased_roots = crate::fixtures::lifecycle_journal().into_payload();
    aliased_roots.staging_root.volume_id = aliased_roots.transaction_root.volume_id.clone();
    aliased_roots.staging_root.file_id = aliased_roots.transaction_root.file_id.clone();
    aliased_roots.staging_root.canonical_path_sha256 = H2.into();
    assert!(LifecycleJournal::new(aliased_roots).is_err());

    let mut same_canonical_root = crate::fixtures::lifecycle_journal().into_payload();
    same_canonical_root.staging_root.canonical_path_sha256 = same_canonical_root
        .transaction_root
        .canonical_path_sha256
        .clone();
    assert!(LifecycleJournal::new(same_canonical_root).is_err());

    for pair in 0..3 {
        let mut case_alias = crate::fixtures::lifecycle_journal().into_payload();
        match pair {
            0 => {
                case_alias.staging_root.canonical_path_sha256 = case_alias
                    .transaction_root
                    .canonical_path_sha256
                    .to_ascii_uppercase();
            }
            1 => {
                case_alias.backup_root.canonical_path_sha256 = case_alias
                    .transaction_root
                    .canonical_path_sha256
                    .to_ascii_uppercase();
            }
            _ => {
                case_alias.backup_root.canonical_path_sha256 = case_alias
                    .staging_root
                    .canonical_path_sha256
                    .to_ascii_uppercase();
            }
        }
        assert!(LifecycleJournal::new(case_alias).is_err());
    }
}

#[test]
fn provider_identity_never_substitutes_for_installed_instance_identity() {
    let first = crate::fixtures::installed_mod_record();
    let mut second_payload = first.clone().into_payload();
    second_payload.instance_id = "fixture-instance-2".into();
    let second = InstalledModRecord::new(second_payload).unwrap();
    assert_eq!(first.mod_id, second.mod_id);
    assert_eq!(first.provider, second.provider);
    assert_ne!(first.instance_id, second.instance_id);
    assert_ne!(first.key(), second.key());

    let mut ledger = crate::fixtures::claims_ledger();
    ledger
        .try_update(|payload| {
            payload.claims[0].owners.insert(second.instance_id.clone());
        })
        .unwrap();
    validate_installation_manifest(&[first.clone(), second.clone()], &ledger).unwrap();

    assert!(validate_installation_manifest(&[first.clone(), first.clone()], &ledger).is_err());
    let mut orphaned = ledger;
    orphaned
        .try_update(|payload| {
            payload.claims[0].owners.insert("ghost-instance".into());
        })
        .unwrap();
    assert!(validate_installation_manifest(&[second], &orphaned).is_err());

    let mut other_installation_payload = crate::fixtures::installed_mod_record().into_payload();
    other_installation_payload.installation_id = "other-installation".into();
    let other_installation = InstalledModRecord::new(other_installation_payload).unwrap();
    assert_eq!(first.instance_id, other_installation.instance_id);
    assert_ne!(first.key(), other_installation.key());
    let mut other_ledger_payload = crate::fixtures::claims_ledger().into_payload();
    other_ledger_payload.installation_id = "other-installation".into();
    let other_ledger = InstallationClaimsLedger::new(other_ledger_payload).unwrap();
    validate_installation_manifest(&[other_installation], &other_ledger).unwrap();
}

#[derive(Clone)]
struct FakeObservation(ObservationSnapshot);

impl RootBoundObservation for FakeObservation {
    fn snapshot(&self) -> &ObservationSnapshot {
        &self.0
    }
}

struct FakeGuard {
    operation_id: String,
    installation_id: String,
    lease_id: String,
    fencing_token: u64,
    operation_revision: u64,
    journal_sequence: u64,
    locked_journal_fingerprint: String,
    expires_at_ms: u64,
    current: bool,
}

impl LifecycleMutationGuard for FakeGuard {
    fn operation_id(&self) -> &str {
        &self.operation_id
    }

    fn installation_id(&self) -> &str {
        &self.installation_id
    }

    fn lease_id(&self) -> &str {
        &self.lease_id
    }

    fn fencing_token(&self) -> u64 {
        self.fencing_token
    }

    fn operation_revision(&self) -> u64 {
        self.operation_revision
    }

    fn journal_sequence(&self) -> u64 {
        self.journal_sequence
    }

    fn locked_journal_fingerprint(&self) -> &str {
        &self.locked_journal_fingerprint
    }

    fn assert_current(&mut self, now_ms: u64) -> Result<(), MutationFenceError> {
        if !self.current {
            return Err(MutationFenceError::LostLease);
        }
        if now_ms >= self.expires_at_ms {
            return Err(MutationFenceError::Expired);
        }
        Ok(())
    }

    fn checkpoint_after_side_effect(
        &mut self,
        now_ms: u64,
        transition: &ValidatedMutationTransition,
    ) -> Result<(), MutationFenceError> {
        self.assert_current(now_ms)?;
        let current = transition.current_journal();
        let next = transition.next_journal();
        if transition.current_journal_fingerprint() != self.locked_journal_fingerprint
            || current.operation_id != self.operation_id
            || current.installation_id != self.installation_id
            || current.lease_id != self.lease_id
            || current.fencing_token != self.fencing_token
            || current.operation_revision != self.operation_revision
            || current.journal_sequence != self.journal_sequence
            || next.operation_id != self.operation_id
            || next.installation_id != self.installation_id
            || next.lease_id != self.lease_id
            || next.fencing_token != self.fencing_token
            || next.operation_revision != self.operation_revision
            || self.journal_sequence.checked_add(1) != Some(next.journal_sequence)
        {
            return Err(MutationFenceError::InvalidJournal);
        }
        self.journal_sequence = next.journal_sequence;
        self.locked_journal_fingerprint = next
            .canonical_fingerprint()
            .map_err(|_| MutationFenceError::InvalidJournal)?;
        Ok(())
    }

    fn checkpoint_after_reconciliation(
        &mut self,
        now_ms: u64,
        reconciliation: &ValidatedMutationReconciliation,
    ) -> Result<(), MutationFenceError> {
        self.assert_current(now_ms)?;
        let current = reconciliation.current_journal();
        let next = reconciliation.next_journal();
        if reconciliation.current_journal_fingerprint() != self.locked_journal_fingerprint
            || current.operation_id != self.operation_id
            || current.installation_id != self.installation_id
            || current.lease_id != self.lease_id
            || current.fencing_token != self.fencing_token
            || current.operation_revision != self.operation_revision
            || current.journal_sequence != self.journal_sequence
            || next.operation_id != self.operation_id
            || next.installation_id != self.installation_id
            || next.lease_id != self.lease_id
            || next.fencing_token != self.fencing_token
            || next.operation_revision != self.operation_revision
            || self.journal_sequence.checked_add(1) != Some(next.journal_sequence)
        {
            return Err(MutationFenceError::InvalidJournal);
        }
        self.journal_sequence = next.journal_sequence;
        self.locked_journal_fingerprint = next
            .canonical_fingerprint()
            .map_err(|_| MutationFenceError::InvalidJournal)?;
        Ok(())
    }
}

struct FakeBoundary {
    transaction_root: RootIdentity,
    roots: Vec<RootIdentity>,
    entries: BTreeMap<(String, String), ObservedFileState>,
}

impl FakeBoundary {
    fn entry_key(root: &RootIdentity, path: &ValidatedRelativePath) -> (String, String) {
        (root.canonical_path_sha256.clone(), path.as_str().to_owned())
    }

    fn ensure_current(&self, observation: &FakeObservation) -> Result<(), FilesystemBoundaryError> {
        if !self.roots.contains(&observation.0.root_identity) {
            return Err(FilesystemBoundaryError::RootIdentityChanged);
        }
        let current = self
            .entries
            .get(&Self::entry_key(
                &observation.0.root_identity,
                &observation.0.path,
            ))
            .cloned()
            .unwrap_or(ObservedFileState::Missing);
        if current != observation.0.state {
            return Err(FilesystemBoundaryError::ObservationChanged);
        }
        Ok(())
    }

    fn receipt(
        guard: &impl LifecycleMutationGuard,
        observation: &FakeObservation,
        sha256: Option<String>,
    ) -> PublicationReceipt {
        PublicationReceipt {
            root_identity: observation.0.root_identity.clone(),
            path: observation.0.path.clone(),
            path_identity_key: observation.0.path_identity_key.clone(),
            sha256,
            operation_id: guard.operation_id().to_owned(),
            lease_id: guard.lease_id().to_owned(),
            fencing_token: guard.fencing_token(),
            operation_revision: guard.operation_revision(),
            journal_sequence: guard.journal_sequence(),
        }
    }

    fn check_guard(
        guard: &mut impl LifecycleMutationGuard,
        now_ms: u64,
        transition: &ValidatedMutationTransition,
    ) -> Result<(), FilesystemBoundaryError> {
        guard.assert_current(now_ms).map_err(|error| match error {
            MutationFenceError::StaleJournalSequence => FilesystemBoundaryError::StaleJournal,
            _ => FilesystemBoundaryError::LostLease,
        })?;
        let current = transition.current_journal();
        if guard.locked_journal_fingerprint() != transition.current_journal_fingerprint()
            || guard.operation_id() != current.operation_id
            || guard.installation_id() != current.installation_id
            || guard.lease_id() != current.lease_id
            || guard.fencing_token() != current.fencing_token
            || guard.operation_revision() != current.operation_revision
            || guard.journal_sequence() != current.journal_sequence
        {
            return Err(FilesystemBoundaryError::StaleJournal);
        }
        Ok(())
    }

    fn check_reconciliation_guard(
        guard: &mut impl LifecycleMutationGuard,
        now_ms: u64,
        reconciliation: &ValidatedMutationReconciliation,
    ) -> Result<(), FilesystemBoundaryError> {
        guard.assert_current(now_ms).map_err(|error| match error {
            MutationFenceError::StaleJournalSequence => FilesystemBoundaryError::StaleJournal,
            _ => FilesystemBoundaryError::LostLease,
        })?;
        let current = reconciliation.current_journal();
        if guard.locked_journal_fingerprint() != reconciliation.current_journal_fingerprint()
            || guard.operation_id() != current.operation_id
            || guard.installation_id() != current.installation_id
            || guard.lease_id() != current.lease_id
            || guard.fencing_token() != current.fencing_token
            || guard.operation_revision() != current.operation_revision
            || guard.journal_sequence() != current.journal_sequence
        {
            return Err(FilesystemBoundaryError::StaleJournal);
        }
        Ok(())
    }

    fn checkpoint(
        guard: &mut impl LifecycleMutationGuard,
        now_ms: u64,
        transition: &ValidatedMutationTransition,
    ) -> Result<(), FilesystemBoundaryError> {
        guard
            .checkpoint_after_side_effect(now_ms, transition)
            .map_err(|error| match error {
                MutationFenceError::StaleJournalSequence => FilesystemBoundaryError::StaleJournal,
                _ => FilesystemBoundaryError::LostLease,
            })
    }

    fn checkpoint_reconciliation(
        guard: &mut impl LifecycleMutationGuard,
        now_ms: u64,
        reconciliation: &ValidatedMutationReconciliation,
    ) -> Result<(), FilesystemBoundaryError> {
        guard
            .checkpoint_after_reconciliation(now_ms, reconciliation)
            .map_err(|error| match error {
                MutationFenceError::StaleJournalSequence => FilesystemBoundaryError::StaleJournal,
                _ => FilesystemBoundaryError::LostLease,
            })
    }
}

impl LifecycleFilesystemBoundary<FakeGuard> for FakeBoundary {
    type Observation = FakeObservation;

    fn root_identity(&self) -> Result<RootIdentity, FilesystemBoundaryError> {
        Ok(self.transaction_root.clone())
    }

    fn observe_no_follow(
        &self,
        expected_root: &RootIdentity,
        path: &ValidatedRelativePath,
    ) -> Result<Self::Observation, FilesystemBoundaryError> {
        if !self.roots.contains(expected_root) {
            return Err(FilesystemBoundaryError::RootIdentityChanged);
        }
        Ok(FakeObservation(ObservationSnapshot {
            root_identity: expected_root.clone(),
            path: path.clone(),
            path_identity_key: path.as_str().to_owned(),
            state: self
                .entries
                .get(&Self::entry_key(expected_root, path))
                .cloned()
                .unwrap_or(ObservedFileState::Missing),
            observation_sequence: 1,
        }))
    }

    fn publish_verified(
        &mut self,
        guard: &mut FakeGuard,
        now_ms: u64,
        staged: &Self::Observation,
        destination: &Self::Observation,
        transition: &ValidatedMutationTransition,
    ) -> Result<PublicationReceipt, FilesystemBoundaryError> {
        Self::check_guard(guard, now_ms, transition)?;
        self.ensure_current(staged)?;
        self.ensure_current(destination)?;
        let expected_output_sha256 = transition.validate_publication(&staged.0, &destination.0)?;
        self.entries.insert(
            Self::entry_key(&destination.0.root_identity, &destination.0.path),
            staged.0.state.clone(),
        );
        Self::checkpoint(guard, now_ms, transition)?;
        Ok(Self::receipt(
            guard,
            destination,
            Some(expected_output_sha256),
        ))
    }

    fn remove_verified(
        &mut self,
        guard: &mut FakeGuard,
        now_ms: u64,
        destination: &Self::Observation,
        transition: &ValidatedMutationTransition,
    ) -> Result<PublicationReceipt, FilesystemBoundaryError> {
        Self::check_guard(guard, now_ms, transition)?;
        self.ensure_current(destination)?;
        transition.validate_removal(&destination.0)?;
        self.entries.remove(&Self::entry_key(
            &destination.0.root_identity,
            &destination.0.path,
        ));
        Self::checkpoint(guard, now_ms, transition)?;
        Ok(Self::receipt(guard, destination, None))
    }

    fn restore_verified_backup(
        &mut self,
        guard: &mut FakeGuard,
        now_ms: u64,
        backup: &Self::Observation,
        destination: &Self::Observation,
        transition: &ValidatedMutationTransition,
    ) -> Result<PublicationReceipt, FilesystemBoundaryError> {
        Self::check_guard(guard, now_ms, transition)?;
        self.ensure_current(backup)?;
        self.ensure_current(destination)?;
        let expected_backup_sha256 =
            transition.validate_backup_restoration(&backup.0, &destination.0)?;
        self.entries.insert(
            Self::entry_key(&destination.0.root_identity, &destination.0.path),
            backup.0.state.clone(),
        );
        Self::checkpoint(guard, now_ms, transition)?;
        Ok(Self::receipt(
            guard,
            destination,
            Some(expected_backup_sha256),
        ))
    }

    fn reconcile_uncertain_effect(
        &mut self,
        guard: &mut FakeGuard,
        now_ms: u64,
        destination: &Self::Observation,
        reconciliation: &ValidatedMutationReconciliation,
    ) -> Result<PublicationReceipt, FilesystemBoundaryError> {
        Self::check_reconciliation_guard(guard, now_ms, reconciliation)?;
        self.ensure_current(destination)?;
        reconciliation.validate_destination_observation(&destination.0)?;
        let sha256 = match &destination.0.state {
            ObservedFileState::Regular { sha256, .. } => Some(sha256.clone()),
            _ => None,
        };
        Self::checkpoint_reconciliation(guard, now_ms, reconciliation)?;
        Ok(Self::receipt(guard, destination, sha256))
    }
}

fn guard_for(journal: &LifecycleJournal) -> FakeGuard {
    FakeGuard {
        installation_id: journal.installation_id.clone(),
        operation_id: journal.operation_id.clone(),
        lease_id: journal.lease_id.clone(),
        fencing_token: journal.fencing_token,
        operation_revision: journal.operation_revision,
        journal_sequence: journal.journal_sequence,
        locked_journal_fingerprint: journal.canonical_fingerprint().unwrap(),
        expires_at_ms: 10,
        current: true,
    }
}

fn applying_context() -> (
    LifecycleJournal,
    LifecycleJournal,
    OperationRecord,
    OperationLease,
    ValidatedMutationTransition,
) {
    let mut current_payload = crate::fixtures::lifecycle_journal().into_payload();
    current_payload.phase = OperationPhase::Applying;
    current_payload.manifest_commit_state = ManifestCommitState::NotStarted;
    current_payload.mutations[0].checkpoint = MutationCheckpoint::BackupVerified;
    let current = LifecycleJournal::new(current_payload).unwrap();

    let mut next_payload = current.clone().into_payload();
    next_payload.journal_sequence = 8;
    next_payload.updated_at_ms += 1;
    next_payload.mutations[0].checkpoint = MutationCheckpoint::Applied;
    let next = LifecycleJournal::new(next_payload).unwrap();

    let mut record_payload = crate::fixtures::operation_record().into_payload();
    record_payload.state = OperationState::Running;
    record_payload.phase = OperationPhase::Applying;
    record_payload.result_fingerprint = None;
    let record = OperationRecord::new(record_payload).unwrap();

    let mut lease = crate::fixtures::operation_lease();
    lease.acquired_at_ms = 1;
    lease.expires_at_ms = 10;
    let transition = ValidatedMutationTransition::new(
        &current,
        &next,
        &record,
        &lease,
        2,
        0,
        MutationSideEffect::Publish,
    )
    .unwrap();
    (current, next, record, lease, transition)
}

fn reconciliation_context(
    action: MutationAction,
    outcome: ReconciliationOutcome,
) -> (
    LifecycleJournal,
    LifecycleJournal,
    OperationRecord,
    OperationLease,
    ValidatedMutationReconciliation,
    ObservationSnapshot,
) {
    let operation = if action == MutationAction::Delete {
        LifecycleOperationKind::Uninstall
    } else {
        LifecycleOperationKind::Install
    };
    let mut current_payload = crate::fixtures::lifecycle_journal().into_payload();
    current_payload.phase = OperationPhase::RollingBack;
    current_payload.operation = operation;
    current_payload.manifest_commit_state = ManifestCommitState::NotStarted;
    let mutation = &mut current_payload.mutations[0];
    mutation.action = action;
    match action {
        MutationAction::Create => {
            mutation.checkpoint = MutationCheckpoint::Staged;
            mutation.previous_sha256 = None;
            mutation.expected_sha256 = Some(H2.into());
            mutation.staging_sha256 = Some(H2.into());
            mutation.backup_path = None;
            mutation.backup_sha256 = None;
        }
        MutationAction::Replace => {
            mutation.checkpoint = MutationCheckpoint::BackupVerified;
        }
        MutationAction::Delete => {
            mutation.checkpoint = MutationCheckpoint::BackupVerified;
            mutation.expected_sha256 = None;
            mutation.staging_path = None;
            mutation.staging_sha256 = None;
        }
    }

    let mut intent = crate::fixtures::operation_intent();
    intent.kind = operation;
    let request = crate::OperationRequest::new("operation-1", "request-1", intent).unwrap();
    current_payload.request_fingerprint = request.request_fingerprint().into();
    let current = LifecycleJournal::new(current_payload).unwrap();

    let mut next_payload = current.clone().into_payload();
    next_payload.journal_sequence += 1;
    next_payload.updated_at_ms += 1;
    next_payload.mutations[0].checkpoint = match outcome {
        ReconciliationOutcome::EffectApplied => MutationCheckpoint::Applied,
        ReconciliationOutcome::EffectNotApplied => MutationCheckpoint::RolledBack,
    };
    let next = LifecycleJournal::new(next_payload).unwrap();

    let mut record_payload = crate::fixtures::operation_record().into_payload();
    record_payload.request = request;
    record_payload.state = OperationState::RecoveryRequired;
    record_payload.phase = OperationPhase::RollingBack;
    record_payload.result_fingerprint = None;
    let record = OperationRecord::new(record_payload).unwrap();
    let mut lease = crate::fixtures::operation_lease();
    lease.acquired_at_ms = 1;
    lease.expires_at_ms = 10;
    let reconciliation = ValidatedMutationReconciliation::new(
        &current,
        &next,
        &record,
        &lease,
        2,
        ReconciliationDecision::new(0, ReconciliationScope::ForwardMutation, outcome),
    )
    .unwrap();

    let state = match (outcome, action) {
        (ReconciliationOutcome::EffectApplied, MutationAction::Create)
        | (ReconciliationOutcome::EffectApplied, MutationAction::Replace) => regular(H2),
        (ReconciliationOutcome::EffectNotApplied, MutationAction::Replace)
        | (ReconciliationOutcome::EffectNotApplied, MutationAction::Delete) => regular(H),
        (ReconciliationOutcome::EffectApplied, MutationAction::Delete)
        | (ReconciliationOutcome::EffectNotApplied, MutationAction::Create) => {
            ObservedFileState::Missing
        }
    };
    let observation = ObservationSnapshot {
        root_identity: current.transaction_root.clone(),
        path: current.mutations[0].path.clone(),
        path_identity_key: current.mutations[0].path_identity_key.clone(),
        state,
        observation_sequence: 1,
    };
    (current, next, record, lease, reconciliation, observation)
}

fn rolling_back_context(
    action: MutationAction,
    checkpoint: MutationCheckpoint,
) -> (LifecycleJournal, OperationRecord, OperationLease) {
    let operation = if action == MutationAction::Delete {
        LifecycleOperationKind::Uninstall
    } else {
        LifecycleOperationKind::Install
    };
    let mut journal_payload = crate::fixtures::lifecycle_journal().into_payload();
    journal_payload.phase = OperationPhase::RollingBack;
    journal_payload.operation = operation;
    journal_payload.manifest_commit_state = ManifestCommitState::NotStarted;
    let mutation = &mut journal_payload.mutations[0];
    mutation.action = action;
    mutation.checkpoint = checkpoint;
    match action {
        MutationAction::Create => {
            mutation.previous_sha256 = None;
            mutation.expected_sha256 = Some(H2.into());
            mutation.staging_sha256 =
                (checkpoint != MutationCheckpoint::Planned).then(|| H2.to_owned());
            mutation.backup_path = None;
            mutation.backup_sha256 = None;
        }
        MutationAction::Replace => {
            mutation.staging_sha256 =
                (checkpoint != MutationCheckpoint::Planned).then(|| H2.to_owned());
            mutation.backup_sha256 = matches!(
                checkpoint,
                MutationCheckpoint::BackupVerified
                    | MutationCheckpoint::Applied
                    | MutationCheckpoint::OutputVerified
                    | MutationCheckpoint::RolledBack
            )
            .then(|| H.to_owned());
        }
        MutationAction::Delete => {
            mutation.expected_sha256 = None;
            mutation.staging_path = None;
            mutation.staging_sha256 = None;
            mutation.backup_sha256 =
                (checkpoint != MutationCheckpoint::Planned).then(|| H.to_owned());
        }
    }

    let mut intent = crate::fixtures::operation_intent();
    intent.kind = operation;
    let request = crate::OperationRequest::new("operation-1", "request-1", intent).unwrap();
    journal_payload.request_fingerprint = request.request_fingerprint().into();
    let journal = LifecycleJournal::new(journal_payload).unwrap();

    let mut record_payload = crate::fixtures::operation_record().into_payload();
    record_payload.request = request;
    record_payload.state = OperationState::RecoveryRequired;
    record_payload.phase = OperationPhase::RollingBack;
    record_payload.result_fingerprint = None;
    let record = OperationRecord::new(record_payload).unwrap();
    let mut lease = crate::fixtures::operation_lease();
    lease.acquired_at_ms = 1;
    lease.expires_at_ms = 10;
    (journal, record, lease)
}

fn boundary_for_publication(
    current: &LifecycleJournal,
) -> (FakeBoundary, ValidatedRelativePath, ValidatedRelativePath) {
    let staged_path = current.mutations[0].staging_path.clone().unwrap();
    let destination_path = current.mutations[0].path.clone();
    let roots = vec![
        current.transaction_root.clone(),
        current.staging_root.clone(),
        current.backup_root.clone(),
    ];
    let entries = BTreeMap::from([
        (
            FakeBoundary::entry_key(&current.staging_root, &staged_path),
            ObservedFileState::Regular {
                sha256: H2.into(),
                file_id: "staged-file".into(),
                link_count: 1,
            },
        ),
        (
            FakeBoundary::entry_key(&current.transaction_root, &destination_path),
            ObservedFileState::Regular {
                sha256: H.into(),
                file_id: "destination-file-1".into(),
                link_count: 1,
            },
        ),
    ]);
    (
        FakeBoundary {
            transaction_root: current.transaction_root.clone(),
            roots,
            entries,
        },
        staged_path,
        destination_path,
    )
}

#[test]
fn mutation_transition_changes_only_the_authorized_checkpoint() {
    let (current, next, record, lease, _) = applying_context();

    let mut unchanged_payload = current.clone().into_payload();
    unchanged_payload.journal_sequence = 8;
    unchanged_payload.updated_at_ms += 1;
    let unchanged = LifecycleJournal::new(unchanged_payload).unwrap();
    assert!(ValidatedMutationTransition::new(
        &current,
        &unchanged,
        &record,
        &lease,
        2,
        0,
        MutationSideEffect::Publish,
    )
    .is_err());

    let mut unrelated_payload = next.clone().into_payload();
    unrelated_payload.pinned = true;
    let unrelated = LifecycleJournal::new(unrelated_payload).unwrap();
    assert!(ValidatedMutationTransition::new(
        &current,
        &unrelated,
        &record,
        &lease,
        2,
        0,
        MutationSideEffect::Publish,
    )
    .is_err());

    assert!(ValidatedMutationTransition::new(
        &current,
        &next,
        &record,
        &lease,
        2,
        0,
        MutationSideEffect::Remove,
    )
    .is_err());
}

#[test]
fn mutation_transition_rejects_terminal_or_nonmutating_authority() {
    let current = crate::fixtures::lifecycle_journal();
    let mut next_payload = current.clone().into_payload();
    next_payload.journal_sequence += 1;
    next_payload.updated_at_ms += 1;
    let next = LifecycleJournal::new(next_payload).unwrap();
    let record = crate::fixtures::operation_record();
    let mut lease = crate::fixtures::operation_lease();
    lease.acquired_at_ms = 1;
    lease.expires_at_ms = 10;
    assert!(ValidatedMutationTransition::new(
        &current,
        &next,
        &record,
        &lease,
        2,
        0,
        MutationSideEffect::Publish,
    )
    .is_err());

    let mut verify_record_payload = record.into_payload();
    verify_record_payload.request = crate::OperationRequest::new(
        "operation-1",
        "request-1",
        crate::OperationIntent {
            installation_id: "fixture-installation".into(),
            kind: LifecycleOperationKind::Verify,
            mod_instance_id: Some("fixture-instance".into()),
            provider: None,
            archive_sha256: None,
            file_plan_fingerprint: None,
            profile_id: None,
        },
    )
    .unwrap();
    verify_record_payload.fencing_token = 0;
    let verify_record = OperationRecord::new(verify_record_payload).unwrap();
    assert!(ValidatedMutationTransition::new(
        &current,
        &next,
        &verify_record,
        &lease,
        2,
        0,
        MutationSideEffect::Publish,
    )
    .is_err());
}

#[test]
fn crash_before_journal_cas_is_reconciled_for_create_replace_and_delete() {
    for action in [
        MutationAction::Create,
        MutationAction::Replace,
        MutationAction::Delete,
    ] {
        for outcome in [
            ReconciliationOutcome::EffectApplied,
            ReconciliationOutcome::EffectNotApplied,
        ] {
            let (current, next, record, lease, reconciliation, observation) =
                reconciliation_context(action, outcome);
            reconciliation
                .validate_destination_observation(&observation)
                .unwrap();

            let mut invalid_observation = observation.clone();
            invalid_observation.state = ObservedFileState::NonRegular;
            assert_eq!(
                reconciliation.validate_destination_observation(&invalid_observation),
                Err(FilesystemBoundaryError::ObservationChanged)
            );

            let mut entries = BTreeMap::new();
            if observation.state != ObservedFileState::Missing {
                entries.insert(
                    FakeBoundary::entry_key(&current.transaction_root, &current.mutations[0].path),
                    observation.state.clone(),
                );
            }
            let mut boundary = FakeBoundary {
                transaction_root: current.transaction_root.clone(),
                roots: vec![
                    current.transaction_root.clone(),
                    current.staging_root.clone(),
                    current.backup_root.clone(),
                ],
                entries,
            };
            let observed = boundary
                .observe_no_follow(&current.transaction_root, &current.mutations[0].path)
                .unwrap();
            let mut guard = guard_for(&current);
            let receipt = boundary
                .reconcile_uncertain_effect(&mut guard, 2, &observed, &reconciliation)
                .unwrap();
            assert_eq!(receipt.journal_sequence, next.journal_sequence);
            assert_eq!(
                guard.locked_journal_fingerprint(),
                next.canonical_fingerprint().unwrap()
            );

            if outcome == ReconciliationOutcome::EffectApplied {
                let mut rolled_back_payload = next.clone().into_payload();
                rolled_back_payload.journal_sequence += 1;
                rolled_back_payload.updated_at_ms += 1;
                rolled_back_payload.mutations[0].checkpoint = MutationCheckpoint::RolledBack;
                let rolled_back = LifecycleJournal::new(rolled_back_payload).unwrap();
                let side_effect = if action == MutationAction::Create {
                    MutationSideEffect::Remove
                } else {
                    MutationSideEffect::RestoreBackup
                };
                ValidatedMutationTransition::new(
                    &next,
                    &rolled_back,
                    &record,
                    &lease,
                    2,
                    0,
                    side_effect,
                )
                .unwrap();
            }
        }
    }
}

#[test]
fn crash_before_rollback_cas_is_reconciled_for_every_mutation() {
    for action in [
        MutationAction::Create,
        MutationAction::Replace,
        MutationAction::Delete,
    ] {
        for checkpoint in [
            MutationCheckpoint::Applied,
            MutationCheckpoint::OutputVerified,
        ] {
            let (current, record, lease) = rolling_back_context(action, checkpoint);
            let side_effect = if action == MutationAction::Create {
                MutationSideEffect::Remove
            } else {
                MutationSideEffect::RestoreBackup
            };

            let mut rolled_back_payload = current.clone().into_payload();
            rolled_back_payload.journal_sequence += 1;
            rolled_back_payload.updated_at_ms += 1;
            rolled_back_payload.mutations[0].checkpoint = MutationCheckpoint::RolledBack;
            let rolled_back = LifecycleJournal::new(rolled_back_payload).unwrap();

            let reconciliation = ValidatedMutationReconciliation::new(
                &current,
                &rolled_back,
                &record,
                &lease,
                2,
                ReconciliationDecision::new(
                    0,
                    ReconciliationScope::Rollback,
                    ReconciliationOutcome::EffectApplied,
                ),
            )
            .unwrap();
            let state = if action == MutationAction::Create {
                ObservedFileState::Missing
            } else {
                regular(H)
            };
            let mut entries = BTreeMap::new();
            if state != ObservedFileState::Missing {
                entries.insert(
                    FakeBoundary::entry_key(&current.transaction_root, &current.mutations[0].path),
                    state,
                );
            }
            let mut boundary = FakeBoundary {
                transaction_root: current.transaction_root.clone(),
                roots: vec![
                    current.transaction_root.clone(),
                    current.staging_root.clone(),
                    current.backup_root.clone(),
                ],
                entries,
            };
            let destination = boundary
                .observe_no_follow(&current.transaction_root, &current.mutations[0].path)
                .unwrap();
            let mut guard = guard_for(&current);
            boundary
                .reconcile_uncertain_effect(&mut guard, 2, &destination, &reconciliation)
                .unwrap();

            let mut self_loop_payload = current.clone().into_payload();
            self_loop_payload.journal_sequence += 1;
            self_loop_payload.updated_at_ms += 1;
            let self_loop = LifecycleJournal::new(self_loop_payload).unwrap();
            assert!(ValidatedMutationReconciliation::new(
                &current,
                &self_loop,
                &record,
                &lease,
                2,
                ReconciliationDecision::new(
                    0,
                    ReconciliationScope::Rollback,
                    ReconciliationOutcome::EffectNotApplied,
                ),
            )
            .is_err());
            ValidatedMutationTransition::new(
                &current,
                &rolled_back,
                &record,
                &lease,
                2,
                0,
                side_effect,
            )
            .unwrap();
        }
    }
}

#[test]
fn every_pre_effect_checkpoint_can_finish_recovery_without_mutation() {
    for (action, checkpoint) in [
        (MutationAction::Create, MutationCheckpoint::Planned),
        (MutationAction::Replace, MutationCheckpoint::Planned),
        (MutationAction::Replace, MutationCheckpoint::Staged),
        (MutationAction::Delete, MutationCheckpoint::Planned),
    ] {
        let (current, record, lease) = rolling_back_context(action, checkpoint);
        let mut next_payload = current.clone().into_payload();
        next_payload.journal_sequence += 1;
        next_payload.updated_at_ms += 1;
        next_payload.mutations[0].checkpoint = MutationCheckpoint::NoEffect;
        let next = LifecycleJournal::new(next_payload).unwrap();
        let reconciliation = ValidatedMutationReconciliation::new(
            &current,
            &next,
            &record,
            &lease,
            2,
            ReconciliationDecision::new(
                0,
                ReconciliationScope::PreEffect,
                ReconciliationOutcome::EffectNotApplied,
            ),
        )
        .unwrap();
        let state = if action == MutationAction::Create {
            ObservedFileState::Missing
        } else {
            regular(H)
        };
        let observation = ObservationSnapshot {
            root_identity: current.transaction_root.clone(),
            path: current.mutations[0].path.clone(),
            path_identity_key: current.mutations[0].path_identity_key.clone(),
            state,
            observation_sequence: 1,
        };
        reconciliation
            .validate_destination_observation(&observation)
            .unwrap();
        assert_eq!(next.mutations[0].checkpoint, MutationCheckpoint::NoEffect);
        assert!(ValidatedMutationReconciliation::new(
            &current,
            &next,
            &record,
            &lease,
            2,
            ReconciliationDecision::new(
                0,
                ReconciliationScope::PreEffect,
                ReconciliationOutcome::EffectApplied,
            ),
        )
        .is_err());
    }
}

#[test]
fn no_effect_is_terminal_recovery_state_only() {
    let mut payload = crate::fixtures::lifecycle_journal().into_payload();
    payload.phase = OperationPhase::Applying;
    payload.manifest_commit_state = ManifestCommitState::NotStarted;
    payload.mutations[0].checkpoint = MutationCheckpoint::NoEffect;
    payload.mutations[0].staging_sha256 = None;
    payload.mutations[0].backup_sha256 = None;
    assert!(LifecycleJournal::new(payload.clone()).is_err());

    payload.phase = OperationPhase::RollingBack;
    LifecycleJournal::new(payload.clone()).unwrap();

    payload.phase = OperationPhase::Complete;
    LifecycleJournal::new(payload).unwrap();
}

#[test]
fn journal_sequence_reserves_deterministic_recovery_headroom() {
    let (template, record, lease) =
        rolling_back_context(MutationAction::Replace, MutationCheckpoint::Planned);
    let mut current_payload = template.into_payload();
    current_payload.journal_sequence = u64::MAX - 3;
    let current = LifecycleJournal::new(current_payload.clone()).unwrap();

    let mut exhausted_payload = current_payload;
    exhausted_payload.journal_sequence = u64::MAX - 2;
    assert!(LifecycleJournal::new(exhausted_payload).is_err());

    let mut no_effect_payload = current.clone().into_payload();
    no_effect_payload.journal_sequence += 1;
    no_effect_payload.updated_at_ms += 1;
    no_effect_payload.mutations[0].checkpoint = MutationCheckpoint::NoEffect;
    let no_effect = LifecycleJournal::new(no_effect_payload).unwrap();
    ValidatedMutationReconciliation::new(
        &current,
        &no_effect,
        &record,
        &lease,
        2,
        ReconciliationDecision::new(
            0,
            ReconciliationScope::PreEffect,
            ReconciliationOutcome::EffectNotApplied,
        ),
    )
    .unwrap();

    let mut cleaning_payload = no_effect.into_payload();
    cleaning_payload.journal_sequence += 1;
    cleaning_payload.updated_at_ms += 1;
    cleaning_payload.phase = OperationPhase::CleaningUp;
    let cleaning = LifecycleJournal::new(cleaning_payload).unwrap();
    let mut complete_payload = cleaning.into_payload();
    complete_payload.journal_sequence += 1;
    complete_payload.updated_at_ms += 1;
    complete_payload.phase = OperationPhase::Complete;
    let complete = LifecycleJournal::new(complete_payload).unwrap();
    assert_eq!(complete.journal_sequence, u64::MAX);
    assert_eq!(
        complete.recovery_disposition(),
        JournalDisposition::Complete
    );

    let (applied_template, applied_record, applied_lease) =
        rolling_back_context(MutationAction::Replace, MutationCheckpoint::Applied);
    let mut applied_payload = applied_template.into_payload();
    applied_payload.journal_sequence = u64::MAX - 3;
    let applied = LifecycleJournal::new(applied_payload).unwrap();
    let mut restored_payload = applied.clone().into_payload();
    restored_payload.journal_sequence += 1;
    restored_payload.updated_at_ms += 1;
    restored_payload.mutations[0].checkpoint = MutationCheckpoint::RolledBack;
    let restored = LifecycleJournal::new(restored_payload).unwrap();
    ValidatedMutationTransition::new(
        &applied,
        &restored,
        &applied_record,
        &applied_lease,
        2,
        0,
        MutationSideEffect::RestoreBackup,
    )
    .unwrap();
    let mut restored_cleaning_payload = restored.into_payload();
    restored_cleaning_payload.journal_sequence += 1;
    restored_cleaning_payload.updated_at_ms += 1;
    restored_cleaning_payload.phase = OperationPhase::CleaningUp;
    let restored_cleaning = LifecycleJournal::new(restored_cleaning_payload).unwrap();
    let mut restored_complete_payload = restored_cleaning.into_payload();
    restored_complete_payload.journal_sequence += 1;
    restored_complete_payload.updated_at_ms += 1;
    restored_complete_payload.phase = OperationPhase::Complete;
    assert_eq!(
        LifecycleJournal::new(restored_complete_payload)
            .unwrap()
            .journal_sequence,
        u64::MAX
    );

    let mut verifying_payload = crate::fixtures::lifecycle_journal().into_payload();
    verifying_payload.phase = OperationPhase::Verifying;
    verifying_payload.manifest_commit_state = ManifestCommitState::NotStarted;
    verifying_payload.journal_sequence = u64::MAX - 5;
    let verifying = LifecycleJournal::new(verifying_payload.clone()).unwrap();
    verifying_payload.journal_sequence += 1;
    assert!(LifecycleJournal::new(verifying_payload).is_err());

    let mut committing_payload = verifying.into_payload();
    committing_payload.journal_sequence += 1;
    committing_payload.updated_at_ms += 1;
    committing_payload.phase = OperationPhase::Committing;
    let committing = LifecycleJournal::new(committing_payload).unwrap();
    let mut temporary_payload = committing.into_payload();
    temporary_payload.journal_sequence += 1;
    temporary_payload.updated_at_ms += 1;
    temporary_payload.manifest_commit_state = ManifestCommitState::TemporaryWritten;
    let temporary = LifecycleJournal::new(temporary_payload).unwrap();
    let mut published_payload = temporary.into_payload();
    published_payload.journal_sequence += 1;
    published_payload.updated_at_ms += 1;
    published_payload.manifest_commit_state = ManifestCommitState::Published;
    let published = LifecycleJournal::new(published_payload).unwrap();
    let mut commit_cleaning_payload = published.into_payload();
    commit_cleaning_payload.journal_sequence += 1;
    commit_cleaning_payload.updated_at_ms += 1;
    commit_cleaning_payload.phase = OperationPhase::CleaningUp;
    let commit_cleaning = LifecycleJournal::new(commit_cleaning_payload).unwrap();
    let mut commit_complete_payload = commit_cleaning.into_payload();
    commit_complete_payload.journal_sequence += 1;
    commit_complete_payload.updated_at_ms += 1;
    commit_complete_payload.phase = OperationPhase::Complete;
    assert_eq!(
        LifecycleJournal::new(commit_complete_payload)
            .unwrap()
            .journal_sequence,
        u64::MAX
    );
}

#[test]
fn expired_writer_is_atomically_rebound_before_reconciliation() {
    let (stalled_journal, _, stalled_record, _, _) = applying_context();
    let mut recovery_record_payload = stalled_record.clone().into_payload();
    recovery_record_payload.state = OperationState::RecoveryRequired;
    recovery_record_payload.phase = OperationPhase::RollingBack;
    recovery_record_payload.updated_at_ms += 1;
    let recovery_record = OperationRecord::new(recovery_record_payload).unwrap();
    let recovery_lease = OperationLease {
        installation_id: stalled_journal.installation_id.clone(),
        operation_id: stalled_journal.operation_id.clone(),
        lease_id: "recovery-lease-2".into(),
        owner_instance_id: "recovery-runtime-2".into(),
        fencing_token: recovery_record.fencing_token,
        acquired_at_ms: 2,
        expires_at_ms: 20,
    };
    let mut recovery_journal_payload = stalled_journal.clone().into_payload();
    recovery_journal_payload.lease_id = recovery_lease.lease_id.clone();
    recovery_journal_payload.recovery_chain_sha256 = stalled_journal
        .next_recovery_chain_sha256(&recovery_lease.lease_id)
        .unwrap();
    recovery_journal_payload.operation_revision = recovery_record.revision;
    recovery_journal_payload.fencing_token = recovery_record.fencing_token;
    recovery_journal_payload.phase = OperationPhase::RollingBack;
    recovery_journal_payload.updated_at_ms += 1;
    recovery_journal_payload.recovery_attempts += 1;
    let recovery_journal = LifecycleJournal::new(recovery_journal_payload).unwrap();
    let rebind = ValidatedRecoveryRebind::new(
        &stalled_journal,
        &stalled_record,
        &recovery_journal,
        &recovery_record,
        &recovery_lease,
        3,
    )
    .unwrap();
    assert_eq!(rebind.stalled_journal(), &stalled_journal);
    assert_eq!(rebind.recovery_journal(), &recovery_journal);
    assert_eq!(
        rebind.stalled_journal().journal_sequence,
        rebind.recovery_journal().journal_sequence
    );

    let mut reconciled_payload = recovery_journal.clone().into_payload();
    reconciled_payload.journal_sequence += 1;
    reconciled_payload.updated_at_ms += 1;
    reconciled_payload.mutations[0].checkpoint = MutationCheckpoint::Applied;
    let reconciled = LifecycleJournal::new(reconciled_payload).unwrap();
    let reconciliation = ValidatedMutationReconciliation::new(
        &recovery_journal,
        &reconciled,
        &recovery_record,
        &recovery_lease,
        3,
        ReconciliationDecision::new(
            0,
            ReconciliationScope::ForwardMutation,
            ReconciliationOutcome::EffectApplied,
        ),
    )
    .unwrap();
    let observation = ObservationSnapshot {
        root_identity: recovery_journal.transaction_root.clone(),
        path: recovery_journal.mutations[0].path.clone(),
        path_identity_key: recovery_journal.mutations[0].path_identity_key.clone(),
        state: regular(H2),
        observation_sequence: 1,
    };
    reconciliation
        .validate_destination_observation(&observation)
        .unwrap();

    let mut unrelated_payload = recovery_journal.clone().into_payload();
    unrelated_payload.pinned = true;
    let unrelated = LifecycleJournal::new(unrelated_payload).unwrap();
    assert!(ValidatedRecoveryRebind::new(
        &stalled_journal,
        &stalled_record,
        &unrelated,
        &recovery_record,
        &recovery_lease,
        3,
    )
    .is_err());

    let mut reused_lease = recovery_lease;
    reused_lease.lease_id = stalled_journal.lease_id.clone();
    assert!(ValidatedRecoveryRebind::new(
        &stalled_journal,
        &stalled_record,
        &recovery_journal,
        &recovery_record,
        &reused_lease,
        3,
    )
    .is_err());
}

#[test]
fn cleaning_up_rebind_preserves_the_terminalization_headroom() {
    for rolled_back in [false, true] {
        let mut stalled_payload = crate::fixtures::lifecycle_journal().into_payload();
        stalled_payload.phase = OperationPhase::CleaningUp;
        stalled_payload.journal_sequence = u64::MAX - 1;
        if rolled_back {
            stalled_payload.operation_revision = u64::MAX - 1;
            stalled_payload.fencing_token = u64::MAX;
            stalled_payload.recovery_attempts = u32::MAX;
            stalled_payload.manifest_commit_state = ManifestCommitState::NotStarted;
            stalled_payload.mutations[0].checkpoint = MutationCheckpoint::NoEffect;
            stalled_payload.mutations[0].staging_sha256 = None;
            stalled_payload.mutations[0].backup_sha256 = None;
        }
        let stalled_journal = LifecycleJournal::new(stalled_payload).unwrap();

        let mut stalled_record_payload = crate::fixtures::operation_record().into_payload();
        stalled_record_payload.state = OperationState::Running;
        stalled_record_payload.phase = OperationPhase::CleaningUp;
        stalled_record_payload.revision = stalled_journal.operation_revision;
        stalled_record_payload.fencing_token = stalled_journal.fencing_token;
        stalled_record_payload.result_fingerprint = None;
        stalled_record_payload.error = None;
        let stalled_record = OperationRecord::new(stalled_record_payload).unwrap();

        let mut recovery_record_payload = stalled_record.clone().into_payload();
        recovery_record_payload.state = OperationState::RecoveryRequired;
        recovery_record_payload.updated_at_ms += 1;
        let recovery_record = OperationRecord::new(recovery_record_payload).unwrap();
        let recovery_lease = OperationLease {
            installation_id: stalled_journal.installation_id.clone(),
            operation_id: stalled_journal.operation_id.clone(),
            lease_id: if rolled_back {
                "cleanup-rollback-lease"
            } else {
                "cleanup-commit-lease"
            }
            .into(),
            owner_instance_id: "cleanup-recovery-runtime".into(),
            fencing_token: recovery_record.fencing_token,
            acquired_at_ms: 2,
            expires_at_ms: 20,
        };
        let mut recovery_journal_payload = stalled_journal.clone().into_payload();
        recovery_journal_payload.lease_id = recovery_lease.lease_id.clone();
        recovery_journal_payload.recovery_chain_sha256 = stalled_journal
            .next_recovery_chain_sha256(&recovery_lease.lease_id)
            .unwrap();
        recovery_journal_payload.operation_revision = recovery_record.revision;
        recovery_journal_payload.fencing_token = recovery_record.fencing_token;
        recovery_journal_payload.updated_at_ms += 1;
        recovery_journal_payload.recovery_attempts =
            stalled_journal.recovery_attempts.saturating_add(1);
        let recovery_journal = LifecycleJournal::new(recovery_journal_payload).unwrap();
        ValidatedRecoveryRebind::new(
            &stalled_journal,
            &stalled_record,
            &recovery_journal,
            &recovery_record,
            &recovery_lease,
            3,
        )
        .unwrap();
        assert_eq!(recovery_journal.phase, OperationPhase::CleaningUp);

        let mut terminal_record_payload = recovery_record.clone().into_payload();
        terminal_record_payload.state = OperationState::Recovered;
        terminal_record_payload.phase = OperationPhase::Complete;
        terminal_record_payload.revision += 1;
        terminal_record_payload.updated_at_ms += 1;
        let terminal_record = OperationRecord::new(terminal_record_payload).unwrap();
        let mut complete_payload = recovery_journal.clone().into_payload();
        complete_payload.journal_sequence += 1;
        complete_payload.operation_revision = terminal_record.revision;
        complete_payload.updated_at_ms += 1;
        complete_payload.phase = OperationPhase::Complete;
        let complete = LifecycleJournal::new(complete_payload).unwrap();
        validate_journal_binding(&complete, &terminal_record, &recovery_lease, 3).unwrap();
        assert_eq!(complete.journal_sequence, u64::MAX);
        if rolled_back {
            assert_eq!(terminal_record.revision, u64::MAX);
        }
    }
}

#[test]
fn verified_output_rebind_resumes_commit_without_sequence_write() {
    let mut stalled_payload = crate::fixtures::lifecycle_journal().into_payload();
    stalled_payload.phase = OperationPhase::Verifying;
    stalled_payload.manifest_commit_state = ManifestCommitState::NotStarted;
    stalled_payload.journal_sequence = u64::MAX - 5;
    let stalled_journal = LifecycleJournal::new(stalled_payload).unwrap();

    let mut stalled_record_payload = crate::fixtures::operation_record().into_payload();
    stalled_record_payload.state = OperationState::Running;
    stalled_record_payload.phase = OperationPhase::Verifying;
    stalled_record_payload.result_fingerprint = None;
    stalled_record_payload.error = None;
    let stalled_record = OperationRecord::new(stalled_record_payload).unwrap();
    let mut recovery_record_payload = stalled_record.clone().into_payload();
    recovery_record_payload.state = OperationState::RecoveryRequired;
    recovery_record_payload.phase = OperationPhase::Committing;
    recovery_record_payload.updated_at_ms += 1;
    let recovery_record = OperationRecord::new(recovery_record_payload).unwrap();
    let recovery_lease = OperationLease {
        installation_id: stalled_journal.installation_id.clone(),
        operation_id: stalled_journal.operation_id.clone(),
        lease_id: "verified-commit-recovery-lease".into(),
        owner_instance_id: "verified-commit-recovery-runtime".into(),
        fencing_token: recovery_record.fencing_token,
        acquired_at_ms: 2,
        expires_at_ms: 20,
    };
    let mut recovery_journal_payload = stalled_journal.clone().into_payload();
    recovery_journal_payload.lease_id = recovery_lease.lease_id.clone();
    recovery_journal_payload.recovery_chain_sha256 = stalled_journal
        .next_recovery_chain_sha256(&recovery_lease.lease_id)
        .unwrap();
    recovery_journal_payload.operation_revision = recovery_record.revision;
    recovery_journal_payload.fencing_token = recovery_record.fencing_token;
    recovery_journal_payload.phase = OperationPhase::Committing;
    recovery_journal_payload.updated_at_ms += 1;
    recovery_journal_payload.recovery_attempts += 1;
    let recovery_journal = LifecycleJournal::new(recovery_journal_payload).unwrap();
    ValidatedRecoveryRebind::new(
        &stalled_journal,
        &stalled_record,
        &recovery_journal,
        &recovery_record,
        &recovery_lease,
        3,
    )
    .unwrap();
    assert_eq!(recovery_journal.phase, OperationPhase::Committing);
    assert_eq!(
        stalled_journal.journal_sequence,
        recovery_journal.journal_sequence
    );
}

#[test]
fn recovery_chain_prevents_lease_cycle_aba_at_saturated_counters() {
    let mut initial_payload = crate::fixtures::lifecycle_journal().into_payload();
    initial_payload.phase = OperationPhase::CleaningUp;
    initial_payload.journal_sequence = u64::MAX - 1;
    initial_payload.operation_revision = u64::MAX - 1;
    initial_payload.fencing_token = u64::MAX;
    initial_payload.recovery_attempts = u32::MAX;
    initial_payload.manifest_commit_state = ManifestCommitState::NotStarted;
    initial_payload.mutations[0].checkpoint = MutationCheckpoint::NoEffect;
    initial_payload.mutations[0].staging_sha256 = None;
    initial_payload.mutations[0].backup_sha256 = None;
    let journal_a = LifecycleJournal::new(initial_payload).unwrap();
    let mut initial_record_payload = crate::fixtures::operation_record().into_payload();
    initial_record_payload.state = OperationState::Running;
    initial_record_payload.phase = OperationPhase::CleaningUp;
    initial_record_payload.revision = u64::MAX - 1;
    initial_record_payload.fencing_token = u64::MAX;
    initial_record_payload.result_fingerprint = None;
    initial_record_payload.error = None;
    let record_a = OperationRecord::new(initial_record_payload).unwrap();

    let rebind = |stalled_journal: &LifecycleJournal,
                  stalled_record: &OperationRecord,
                  next_lease_id: &str| {
        let mut recovery_record_payload = stalled_record.clone().into_payload();
        recovery_record_payload.state = OperationState::RecoveryRequired;
        recovery_record_payload.phase = OperationPhase::CleaningUp;
        let recovery_record = OperationRecord::new(recovery_record_payload).unwrap();
        let recovery_lease = OperationLease {
            installation_id: stalled_journal.installation_id.clone(),
            operation_id: stalled_journal.operation_id.clone(),
            lease_id: next_lease_id.into(),
            owner_instance_id: "saturated-recovery-runtime".into(),
            fencing_token: u64::MAX,
            acquired_at_ms: 1_700_000_000_200,
            expires_at_ms: 1_700_000_001_200,
        };
        let mut recovery_journal_payload = stalled_journal.clone().into_payload();
        recovery_journal_payload.lease_id = next_lease_id.into();
        recovery_journal_payload.recovery_chain_sha256 = stalled_journal
            .next_recovery_chain_sha256(next_lease_id)
            .unwrap();
        let recovery_journal = LifecycleJournal::new(recovery_journal_payload).unwrap();
        ValidatedRecoveryRebind::new(
            stalled_journal,
            stalled_record,
            &recovery_journal,
            &recovery_record,
            &recovery_lease,
            1_700_000_000_500,
        )
        .unwrap();
        (recovery_journal, recovery_record, recovery_lease)
    };

    let (journal_b_first, record_b_first, _) = rebind(&journal_a, &record_a, "lease-b");
    let (journal_a_second, record_a_second, _) =
        rebind(&journal_b_first, &record_b_first, "lease-a");
    let (journal_b_second, record_b_second, _) =
        rebind(&journal_a_second, &record_a_second, "lease-b");
    assert_eq!(journal_b_first.lease_id, journal_b_second.lease_id);
    assert_eq!(record_b_first, record_b_second);
    assert_ne!(
        journal_b_first.recovery_chain_sha256,
        journal_b_second.recovery_chain_sha256
    );
    assert_ne!(
        journal_b_first.canonical_fingerprint().unwrap(),
        journal_b_second.canonical_fingerprint().unwrap()
    );
}

#[test]
fn mutation_guard_is_bound_to_the_complete_locked_journal() {
    let (current, _, record, lease, _) = applying_context();
    let mut alternate_payload = current.clone().into_payload();
    alternate_payload.mutations[0].path =
        ValidatedRelativePath::parse("mods/alternate.dat").unwrap();
    alternate_payload.mutations[0].path_identity_key = "mods/alternate.dat".into();
    let alternate = LifecycleJournal::new(alternate_payload).unwrap();
    assert_ne!(
        current.canonical_fingerprint().unwrap(),
        alternate.canonical_fingerprint().unwrap()
    );
    let mut alternate_next_payload = alternate.clone().into_payload();
    alternate_next_payload.journal_sequence += 1;
    alternate_next_payload.updated_at_ms += 1;
    alternate_next_payload.mutations[0].checkpoint = MutationCheckpoint::Applied;
    let alternate_next = LifecycleJournal::new(alternate_next_payload).unwrap();
    let alternate_transition = ValidatedMutationTransition::new(
        &alternate,
        &alternate_next,
        &record,
        &lease,
        2,
        0,
        MutationSideEffect::Publish,
    )
    .unwrap();

    let (mut boundary, staged_path, destination_path) = boundary_for_publication(&current);
    let staged = boundary
        .observe_no_follow(&current.staging_root, &staged_path)
        .unwrap();
    let destination = boundary
        .observe_no_follow(&current.transaction_root, &destination_path)
        .unwrap();
    let original = boundary.entries.clone();
    assert_eq!(
        boundary.publish_verified(
            &mut guard_for(&current),
            2,
            &staged,
            &destination,
            &alternate_transition,
        ),
        Err(FilesystemBoundaryError::StaleJournal)
    );
    assert_eq!(boundary.entries, original);
}

#[test]
fn publication_observations_are_bound_to_the_journal_paths_and_roots() {
    let (current, _, _, _, transition) = applying_context();
    let staged_path = current.mutations[0].staging_path.clone().unwrap();
    let staged = ObservationSnapshot {
        root_identity: current.staging_root.clone(),
        path: staged_path.clone(),
        path_identity_key: staged_path.as_str().into(),
        state: regular(H2),
        observation_sequence: 1,
    };
    let wrong_path = ValidatedRelativePath::parse("mods/wrong.dat").unwrap();
    let destination = ObservationSnapshot {
        root_identity: current.transaction_root.clone(),
        path: wrong_path.clone(),
        path_identity_key: wrong_path.as_str().into(),
        state: regular(H),
        observation_sequence: 1,
    };
    assert_eq!(
        transition.validate_publication(&staged, &destination),
        Err(FilesystemBoundaryError::ObservationChanged)
    );

    let mut wrong_root = staged;
    wrong_root.root_identity = current.transaction_root.clone();
    let destination = ObservationSnapshot {
        root_identity: current.transaction_root.clone(),
        path: current.mutations[0].path.clone(),
        path_identity_key: current.mutations[0].path_identity_key.clone(),
        state: regular(H),
        observation_sequence: 1,
    };
    assert_eq!(
        transition.validate_publication(&wrong_root, &destination),
        Err(FilesystemBoundaryError::RootIdentityChanged)
    );
}

#[test]
fn publication_rejects_same_hash_replacement_and_root_replacement() {
    let (current, _, _, _, transition) = applying_context();
    let (mut boundary, staged_path, destination_path) = boundary_for_publication(&current);
    let staged = boundary
        .observe_no_follow(&current.staging_root, &staged_path)
        .unwrap();
    let destination = boundary
        .observe_no_follow(&current.transaction_root, &destination_path)
        .unwrap();
    boundary.entries.insert(
        FakeBoundary::entry_key(&current.transaction_root, &destination_path),
        ObservedFileState::Regular {
            sha256: H.into(),
            file_id: "destination-file-2".into(),
            link_count: 1,
        },
    );
    assert_eq!(
        boundary.publish_verified(
            &mut guard_for(&current),
            2,
            &staged,
            &destination,
            &transition,
        ),
        Err(FilesystemBoundaryError::ObservationChanged)
    );

    let destination = boundary
        .observe_no_follow(&current.transaction_root, &destination_path)
        .unwrap();
    boundary
        .roots
        .retain(|root| root != &current.transaction_root);
    let mut replaced_root = current.transaction_root.clone();
    replaced_root.file_id = "replaced-root".into();
    boundary.roots.push(replaced_root);
    assert_eq!(
        boundary.publish_verified(
            &mut guard_for(&current),
            2,
            &staged,
            &destination,
            &transition,
        ),
        Err(FilesystemBoundaryError::RootIdentityChanged)
    );
}

#[test]
fn publication_requires_a_live_guard_and_durable_journal_cas() {
    let (current, _, _, _, transition) = applying_context();
    let (mut boundary, staged_path, destination_path) = boundary_for_publication(&current);
    let original = ObservedFileState::Regular {
        sha256: H.into(),
        file_id: "destination-file-1".into(),
        link_count: 1,
    };
    let staged = boundary
        .observe_no_follow(&current.staging_root, &staged_path)
        .unwrap();
    let destination = boundary
        .observe_no_follow(&current.transaction_root, &destination_path)
        .unwrap();

    let mut expired = guard_for(&current);
    expired.expires_at_ms = 2;
    assert_eq!(
        boundary.publish_verified(&mut expired, 2, &staged, &destination, &transition),
        Err(FilesystemBoundaryError::LostLease)
    );
    assert_eq!(
        boundary.entries.get(&FakeBoundary::entry_key(
            &current.transaction_root,
            &destination_path,
        )),
        Some(&original)
    );

    let mut live = guard_for(&current);
    let receipt = boundary
        .publish_verified(&mut live, 2, &staged, &destination, &transition)
        .unwrap();
    assert_eq!(receipt.journal_sequence, 8);
    assert_eq!(live.journal_sequence(), 8);
}
