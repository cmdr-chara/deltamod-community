use super::*;

impl ProfileSwitchPlan {
    pub fn build(
        current: Option<&InstallationManifest>,
        previous_active: Option<&ProfileLockfile>,
        target: &ProfileLockfile,
    ) -> Result<Self, ProfileError> {
        target.validate()?;
        if let Some(manifest) = current {
            validate_installation_manifest(&manifest.records, &manifest.ledger)
                .map_err(|_| ProfileError::Invalid("current manifest"))?;
            if manifest.installation_id() != target.installation_id {
                return Err(ProfileError::InstallationMismatch);
            }
        }
        if let Some(active) = previous_active {
            active.validate()?;
            if active.installation_id != target.installation_id || active.game_id != target.game_id
            {
                return Err(ProfileError::InstallationMismatch);
            }
        }

        let current_records: BTreeMap<_, _> = current
            .into_iter()
            .flat_map(|manifest| &manifest.records)
            .map(|record| (record.instance_id.as_str(), record))
            .collect();
        let target_ids: BTreeSet<_> = target
            .mods
            .iter()
            .map(|item| item.instance_id.as_str())
            .collect();
        let mut removals: Vec<_> = current_records
            .values()
            .filter(|record| !target_ids.contains(record.instance_id.as_str()))
            .map(|record| ProfileRemoval {
                instance_id: record.instance_id.clone(),
                mod_id: record.mod_id.clone(),
            })
            .collect();
        removals.sort_by(|left, right| left.instance_id.cmp(&right.instance_id));

        let current_order: BTreeMap<_, _> = previous_active.map_or_else(
            || {
                current
                    .into_iter()
                    .flat_map(|manifest| &manifest.records)
                    .enumerate()
                    .map(|(index, record)| (record.instance_id.as_str(), index as u32))
                    .collect()
            },
            |active| {
                active
                    .mods
                    .iter()
                    .map(|item| (item.instance_id.as_str(), item.order))
                    .collect()
            },
        );
        let active_mods: BTreeMap<_, _> = previous_active
            .into_iter()
            .flat_map(|active| &active.mods)
            .map(|item| (item.instance_id.as_str(), item))
            .collect();
        let mut installs = Vec::new();
        let mut updates = Vec::new();
        let mut retained = Vec::new();
        let mut order_changes = Vec::new();
        for locked in &target.mods {
            let Some(installed) = current_records.get(locked.instance_id.as_str()) else {
                installs.push(ProfileChange {
                    target: locked.clone(),
                    reasons: Vec::new(),
                });
                continue;
            };
            let mut reasons = Vec::new();
            if installed.mod_id != locked.mod_id {
                reasons.push(ProfileUpdateReason::ModIdentity);
            }
            if installed.display_name != locked.display_name {
                reasons.push(ProfileUpdateReason::DisplayName);
            }
            if installed.version != locked.version {
                reasons.push(ProfileUpdateReason::Version);
            }
            if installed.provider != locked.provider {
                reasons.push(ProfileUpdateReason::Provider);
            }
            if installed.archive_sha256.as_deref() != Some(locked.archive_sha256.as_str()) {
                reasons.push(ProfileUpdateReason::ArchiveSha256);
            }
            if installed.file_plan_fingerprint != locked.file_plan_fingerprint {
                reasons.push(ProfileUpdateReason::FilePlanFingerprint);
            }
            let active_configuration = active_mods
                .get(locked.instance_id.as_str())
                .and_then(|item| item.configuration_fingerprint.as_deref());
            if active_configuration != locked.configuration_fingerprint.as_deref() {
                reasons.push(ProfileUpdateReason::ConfigurationFingerprint);
            }
            if reasons.is_empty() {
                retained.push(locked.clone());
            } else {
                updates.push(ProfileChange {
                    target: locked.clone(),
                    reasons,
                });
            }
            if let Some(previous_order) = current_order.get(locked.instance_id.as_str()) {
                if *previous_order != locked.order {
                    order_changes.push(ProfileOrderChange {
                        instance_id: locked.instance_id.clone(),
                        previous_order: *previous_order,
                        target_order: locked.order,
                    });
                }
            }
        }

        let current_manifest = current.map(manifest_fingerprint).transpose()?;
        let source_installation_id = current.map(|manifest| manifest.installation_id().to_owned());
        let previous_profile_id = previous_active.map(|profile| profile.profile_id.clone());
        let previous_lock = previous_active
            .map(ProfileLockfile::fingerprint)
            .transpose()?;
        let target_lock = target.fingerprint()?;
        let plan_fingerprint = profile_switch_plan_fingerprint(ProfilePlanFingerprintMaterial {
            version: PROFILE_PLAN_CANONICALIZATION_VERSION,
            installation_id: &target.installation_id,
            target_profile_id: &target.profile_id,
            source_installation_id: source_installation_id.as_deref(),
            source_generation: current.map(InstallationManifest::generation),
            current_manifest: current_manifest.as_deref(),
            previous_profile_id: previous_profile_id.as_deref(),
            previous_lock: previous_lock.as_deref(),
            target_lock: &target_lock,
            removals: &removals,
            installs: &installs,
            updates: &updates,
            retained: &retained,
            order_changes: &order_changes,
            lease_contract: ProfileLeaseContract::OneInstallationLease,
            operation_engine: ProfileOperationEngine::ExistingLifecycleOperations,
            commit_condition: ProfileCommitCondition::AllLifecycleOperationsVerified,
            failure_policy: ProfileFailurePolicy::RollBackAndKeepPreviousActive,
        })?;

        let mut operation_specs: Vec<_> = removals
            .iter()
            .map(|item| (LifecycleOperationKind::Uninstall, item.instance_id.clone()))
            .collect();
        operation_specs.extend(updates.iter().map(|change| {
            (
                LifecycleOperationKind::Update,
                change.target.instance_id.clone(),
            )
        }));
        operation_specs.extend(installs.iter().map(|change| {
            (
                LifecycleOperationKind::Install,
                change.target.instance_id.clone(),
            )
        }));
        let operations = operation_specs
            .into_iter()
            .enumerate()
            .map(|(index, (kind, instance_id))| {
                let operation_id = profile_operation_identity(
                    b"deltamod:profile-operation-id:v1\0",
                    &plan_fingerprint,
                    kind,
                    &instance_id,
                );
                let idempotency_key = profile_operation_identity(
                    b"deltamod:profile-idempotency-key:v1\0",
                    &plan_fingerprint,
                    kind,
                    &instance_id,
                );
                PlannedProfileOperation {
                    sequence: index as u32,
                    kind,
                    instance_id,
                    operation_id,
                    idempotency_key,
                }
            })
            .collect();

        Ok(Self {
            installation_id: target.installation_id.clone(),
            target_profile_id: target.profile_id.clone(),
            source_installation_id,
            source_manifest_generation: current.map(InstallationManifest::generation),
            source_manifest_fingerprint: current_manifest,
            previous_lock_fingerprint: previous_lock,
            target_lock_fingerprint: target_lock,
            removals,
            installs,
            updates,
            retained,
            order_changes,
            operations,
            lease_contract: ProfileLeaseContract::OneInstallationLease,
            operation_engine: ProfileOperationEngine::ExistingLifecycleOperations,
            commit_boundary: ProfileCommitBoundary {
                previous_profile_id,
                target_profile_id: target.profile_id.clone(),
                condition: ProfileCommitCondition::AllLifecycleOperationsVerified,
                on_failure: ProfileFailurePolicy::RollBackAndKeepPreviousActive,
            },
            fingerprint: plan_fingerprint,
        })
    }

    #[must_use]
    pub fn installation_id(&self) -> &str {
        &self.installation_id
    }

    #[must_use]
    pub fn target_profile_id(&self) -> &str {
        &self.target_profile_id
    }

    #[must_use]
    pub fn source_installation_id(&self) -> Option<&str> {
        self.source_installation_id.as_deref()
    }

    #[must_use]
    pub const fn source_manifest_generation(&self) -> Option<u64> {
        self.source_manifest_generation
    }

    #[must_use]
    pub fn source_manifest_fingerprint(&self) -> Option<&str> {
        self.source_manifest_fingerprint.as_deref()
    }

    #[must_use]
    pub fn previous_lock_fingerprint(&self) -> Option<&str> {
        self.previous_lock_fingerprint.as_deref()
    }

    #[must_use]
    pub fn target_lock_fingerprint(&self) -> &str {
        &self.target_lock_fingerprint
    }

    #[must_use]
    pub fn removals(&self) -> &[ProfileRemoval] {
        &self.removals
    }

    #[must_use]
    pub fn installs(&self) -> &[ProfileChange] {
        &self.installs
    }

    #[must_use]
    pub fn updates(&self) -> &[ProfileChange] {
        &self.updates
    }

    #[must_use]
    pub fn retained(&self) -> &[LockedProfileMod] {
        &self.retained
    }

    #[must_use]
    pub fn order_changes(&self) -> &[ProfileOrderChange] {
        &self.order_changes
    }

    #[must_use]
    pub fn operations(&self) -> &[PlannedProfileOperation] {
        &self.operations
    }

    #[must_use]
    pub const fn lease_contract(&self) -> ProfileLeaseContract {
        self.lease_contract
    }

    #[must_use]
    pub const fn operation_engine(&self) -> ProfileOperationEngine {
        self.operation_engine
    }

    #[must_use]
    pub fn commit_boundary(&self) -> &ProfileCommitBoundary {
        &self.commit_boundary
    }

    #[must_use]
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub(super) fn integrity_valid(&self) -> bool {
        let source_presence = [
            self.source_installation_id.is_some(),
            self.source_manifest_generation.is_some(),
            self.source_manifest_fingerprint.is_some(),
        ];
        if source_presence
            .iter()
            .any(|present| *present != source_presence[0])
            || self
                .source_installation_id
                .as_deref()
                .is_some_and(|source| source != self.installation_id)
            || (self.previous_lock_fingerprint.is_some()
                != self.commit_boundary.previous_profile_id.is_some())
            || self.commit_boundary.target_profile_id != self.target_profile_id
            || self.lease_contract != ProfileLeaseContract::OneInstallationLease
            || self.operation_engine != ProfileOperationEngine::ExistingLifecycleOperations
            || self.commit_boundary.condition
                != ProfileCommitCondition::AllLifecycleOperationsVerified
            || self.commit_boundary.on_failure
                != ProfileFailurePolicy::RollBackAndKeepPreviousActive
        {
            return false;
        }
        let expected_fingerprint =
            profile_switch_plan_fingerprint(ProfilePlanFingerprintMaterial {
                version: PROFILE_PLAN_CANONICALIZATION_VERSION,
                installation_id: &self.installation_id,
                target_profile_id: &self.target_profile_id,
                source_installation_id: self.source_installation_id.as_deref(),
                source_generation: self.source_manifest_generation,
                current_manifest: self.source_manifest_fingerprint.as_deref(),
                previous_profile_id: self.commit_boundary.previous_profile_id.as_deref(),
                previous_lock: self.previous_lock_fingerprint.as_deref(),
                target_lock: &self.target_lock_fingerprint,
                removals: &self.removals,
                installs: &self.installs,
                updates: &self.updates,
                retained: &self.retained,
                order_changes: &self.order_changes,
                lease_contract: self.lease_contract,
                operation_engine: self.operation_engine,
                commit_condition: self.commit_boundary.condition,
                failure_policy: self.commit_boundary.on_failure,
            });
        if expected_fingerprint.as_deref() != Ok(self.fingerprint.as_str()) {
            return false;
        }

        let expected_operations: Vec<_> = self
            .removals
            .iter()
            .map(|item| (LifecycleOperationKind::Uninstall, item.instance_id.as_str()))
            .chain(self.updates.iter().map(|change| {
                (
                    LifecycleOperationKind::Update,
                    change.target.instance_id.as_str(),
                )
            }))
            .chain(self.installs.iter().map(|change| {
                (
                    LifecycleOperationKind::Install,
                    change.target.instance_id.as_str(),
                )
            }))
            .collect();
        if expected_operations.len() != self.operations.len() {
            return false;
        }
        expected_operations
            .iter()
            .zip(&self.operations)
            .enumerate()
            .all(|(index, ((kind, instance_id), operation))| {
                u32::try_from(index).ok() == Some(operation.sequence)
                    && *kind == operation.kind
                    && *instance_id == operation.instance_id
                    && operation.operation_id
                        == profile_operation_identity(
                            b"deltamod:profile-operation-id:v1\0",
                            &self.fingerprint,
                            *kind,
                            instance_id,
                        )
                    && operation.idempotency_key
                        == profile_operation_identity(
                            b"deltamod:profile-idempotency-key:v1\0",
                            &self.fingerprint,
                            *kind,
                            instance_id,
                        )
            })
    }

    #[must_use]
    pub fn is_noop(&self) -> bool {
        self.operations.is_empty() && self.order_changes.is_empty()
    }

    pub fn preflight(
        &self,
        current: Option<&InstallationManifest>,
        resolved: &[ValidatedInstallPlan],
    ) -> ProfilePreflightReport {
        if !self.integrity_valid() {
            return ProfilePreflightReport {
                plan_fingerprint: self.fingerprint.clone(),
                disposition: ProfilePreflightDisposition::Blocked,
                errors: vec![ProfilePreflightError::PlanIntegrityMismatch],
                path_conflicts: Vec::new(),
                operations: Vec::new(),
            };
        }
        let mut errors = Vec::new();
        let source_matches = match current {
            Some(manifest) => {
                validate_installation_manifest(&manifest.records, &manifest.ledger).is_ok()
                    && self.source_installation_id.as_deref() == Some(manifest.installation_id())
                    && self.source_manifest_generation == Some(manifest.generation())
                    && manifest_fingerprint(manifest).ok().as_ref()
                        == self.source_manifest_fingerprint.as_ref()
            }
            None => {
                self.source_installation_id.is_none()
                    && self.source_manifest_generation.is_none()
                    && self.source_manifest_fingerprint.is_none()
            }
        };
        if !source_matches {
            errors.push(ProfilePreflightError::StaleManifest);
        }
        let expected_changes: Vec<_> = self
            .operations
            .iter()
            .filter(|operation| {
                matches!(
                    operation.kind,
                    LifecycleOperationKind::Install | LifecycleOperationKind::Update
                )
            })
            .collect();
        let expected_by_instance: BTreeMap<_, _> = expected_changes
            .iter()
            .map(|operation| (operation.instance_id.as_str(), *operation))
            .collect();
        let mut resolved_by_instance: BTreeMap<String, Vec<&ValidatedInstallPlan>> =
            BTreeMap::new();
        for plan in resolved {
            resolved_by_instance
                .entry(plan.metadata().instance_id.clone())
                .or_default()
                .push(plan);
        }
        for (instance_id, plans) in &resolved_by_instance {
            if !expected_by_instance.contains_key(instance_id.as_str()) {
                errors.push(ProfilePreflightError::UnexpectedResolvedPlan {
                    instance_id: instance_id.clone(),
                });
            } else if plans.len() != 1 {
                errors.push(ProfilePreflightError::DuplicateResolvedPlan {
                    instance_id: instance_id.clone(),
                });
            }
        }

        let mut files_by_instance: BTreeMap<String, &[crate::InstallFilePlan]> = BTreeMap::new();
        for expected in &expected_changes {
            let Some(plans) = resolved_by_instance.get(&expected.instance_id) else {
                errors.push(ProfilePreflightError::MissingResolvedPlan {
                    instance_id: expected.instance_id.clone(),
                });
                continue;
            };
            if plans.len() != 1 {
                continue;
            }
            let plan = plans[0];
            let target = self
                .installs
                .iter()
                .chain(&self.updates)
                .find(|change| change.target.instance_id == expected.instance_id)
                .expect("switch operations are derived from changes");
            if plan.request().operation_id() != expected.operation_id
                || plan.request().idempotency_key() != expected.idempotency_key
            {
                errors.push(ProfilePreflightError::OperationBindingMismatch {
                    instance_id: expected.instance_id.clone(),
                });
            }
            if plan.request().intent().kind != expected.kind
                || plan.request().intent().installation_id != self.installation_id
                || plan.request().intent().profile_id.as_deref()
                    != Some(self.target_profile_id.as_str())
                || plan.metadata().mod_id != target.target.mod_id
                || plan.metadata().display_name != target.target.display_name
                || plan.metadata().version != target.target.version
                || plan.metadata().provider != target.target.provider
                || plan.metadata().archive_sha256.as_deref()
                    != Some(target.target.archive_sha256.as_str())
                || plan.source_fingerprint() != target.target.file_plan_fingerprint
                // A stable source identity cannot authorize new adoption
                // preconditions absent from the frozen profile. Preserve the
                // original full-plan binding whenever adoption is requested.
                || (plan.files().iter().any(|file| file.expected_previous_sha256.is_some())
                    && plan.fingerprint() != target.target.file_plan_fingerprint)
            {
                errors.push(ProfilePreflightError::ExactIdentityMismatch {
                    instance_id: expected.instance_id.clone(),
                });
            }
            if target
                .reasons
                .contains(&ProfileUpdateReason::ConfigurationFingerprint)
                && !target
                    .reasons
                    .contains(&ProfileUpdateReason::FilePlanFingerprint)
            {
                errors.push(ProfilePreflightError::ConfigurationNotMaterialized {
                    instance_id: expected.instance_id.clone(),
                });
            }
            files_by_instance.insert(expected.instance_id.clone(), plan.files());
        }

        let current_records: BTreeMap<_, _> = current
            .into_iter()
            .flat_map(|manifest| &manifest.records)
            .map(|record| (record.instance_id.as_str(), record))
            .collect();
        let mut claims_by_identity: BTreeMap<String, DesiredProfileFile> = BTreeMap::new();
        let mut claims_by_path: BTreeMap<ValidatedRelativePath, DesiredProfileFile> =
            BTreeMap::new();
        let mut conflicts = Vec::new();
        let mut desired: Vec<_> = self
            .installs
            .iter()
            .chain(&self.updates)
            .map(|change| &change.target)
            .chain(self.retained.iter())
            .collect();
        desired.sort_by_key(|item| item.order);
        for item in desired {
            let planned_files = files_by_instance.get(item.instance_id.as_str()).copied();
            let installed_files = current_records
                .get(item.instance_id.as_str())
                .map(|record| record.files.as_slice());
            if let Some(files) = planned_files {
                for file in files {
                    collect_profile_file(
                        &mut claims_by_identity,
                        &mut claims_by_path,
                        &mut conflicts,
                        DesiredProfileFile {
                            instance_id: item.instance_id.clone(),
                            path: file.path.clone(),
                            path_identity_key: file.path_identity_key.clone(),
                            sha256: file.sha256.to_ascii_lowercase(),
                        },
                    );
                }
            } else if let Some(files) = installed_files {
                for file in files {
                    collect_profile_file(
                        &mut claims_by_identity,
                        &mut claims_by_path,
                        &mut conflicts,
                        DesiredProfileFile {
                            instance_id: item.instance_id.clone(),
                            path: file.path.clone(),
                            path_identity_key: file.path_identity_key.clone(),
                            sha256: file.expected_sha256.to_ascii_lowercase(),
                        },
                    );
                }
            }
        }
        conflicts.sort_by(|left, right| {
            left.path_identity_key
                .cmp(&right.path_identity_key)
                .then_with(|| left.first_instance_id.cmp(&right.first_instance_id))
                .then_with(|| left.second_instance_id.cmp(&right.second_instance_id))
        });
        let mut execution_operations = Vec::new();
        if errors.is_empty() && conflicts.is_empty() {
            match schedule_profile_operations(self, current, &files_by_instance) {
                Ok(operations) => execution_operations = operations,
                Err(error) => errors.push(error),
            }
        }
        let disposition = if !errors.is_empty() || !conflicts.is_empty() {
            ProfilePreflightDisposition::Blocked
        } else if self.is_noop() {
            ProfilePreflightDisposition::NoOp
        } else {
            ProfilePreflightDisposition::Ready
        };
        ProfilePreflightReport {
            plan_fingerprint: self.fingerprint.clone(),
            disposition,
            errors,
            path_conflicts: conflicts,
            operations: execution_operations,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProfilePreflightError {
    PlanIntegrityMismatch,
    StaleManifest,
    MissingResolvedPlan { instance_id: String },
    UnexpectedResolvedPlan { instance_id: String },
    DuplicateResolvedPlan { instance_id: String },
    OperationBindingMismatch { instance_id: String },
    ExactIdentityMismatch { instance_id: String },
    ConfigurationNotMaterialized { instance_id: String },
    UnsafeOwnershipTransition,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProfilePathConflictReason {
    DifferentContent,
    AliasedIdentity,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProfilePathConflict {
    pub path: ValidatedRelativePath,
    pub path_identity_key: String,
    pub first_instance_id: String,
    pub second_instance_id: String,
    pub reason: ProfilePathConflictReason,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProfilePreflightDisposition {
    Ready,
    NoOp,
    Blocked,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProfilePreflightReport {
    plan_fingerprint: String,
    disposition: ProfilePreflightDisposition,
    errors: Vec<ProfilePreflightError>,
    path_conflicts: Vec<ProfilePathConflict>,
    /// Deterministic dependency-safe order. Empty whenever preflight blocks.
    operations: Vec<PlannedProfileOperation>,
}

impl ProfilePreflightReport {
    #[must_use]
    pub fn plan_fingerprint(&self) -> &str {
        &self.plan_fingerprint
    }

    #[must_use]
    pub const fn disposition(&self) -> ProfilePreflightDisposition {
        self.disposition
    }

    #[must_use]
    pub fn errors(&self) -> &[ProfilePreflightError] {
        &self.errors
    }

    #[must_use]
    pub fn path_conflicts(&self) -> &[ProfilePathConflict] {
        &self.path_conflicts
    }

    #[must_use]
    pub fn operations(&self) -> &[PlannedProfileOperation] {
        &self.operations
    }
}
