use super::*;

impl ReleaseARuntime {
    pub fn verify_installation<W>(
        &self,
        scope: &VerificationScope,
        workspace: &W,
    ) -> Result<MaintenanceReport, MaintenanceFailure>
    where
        W: LifecycleWorkspace,
    {
        self.verify_scoped(scope, workspace, None)
    }

    pub fn verify_installation_with_sources<W, S>(
        &self,
        scope: &VerificationScope,
        workspace: &W,
        sources: &S,
    ) -> Result<MaintenanceReport, MaintenanceFailure>
    where
        W: LifecycleWorkspace,
        S: RepairSourceCatalog,
    {
        self.verify_scoped(scope, workspace, Some(sources))
    }

    fn verify_scoped<W>(
        &self,
        scope: &VerificationScope,
        workspace: &W,
        sources: Option<&dyn RepairSourceCatalog>,
    ) -> Result<MaintenanceReport, MaintenanceFailure>
    where
        W: LifecycleWorkspace,
    {
        let manifest = self
            .store()
            .manifest(scope.installation_id())
            .map_err(|error| maintenance_store_failure(error, None))?
            .ok_or_else(|| {
                maintenance_failure(
                    ProductErrorCode::InvalidRequest,
                    "lifecycle.installation_not_found",
                    None,
                    None,
                    false,
                    RecoveryAction::NoAction,
                    BTreeMap::from([("installation_id".into(), scope.installation_id().into())]),
                    None,
                )
            })?;
        let selected_records: Vec<&InstalledModRecord> = match scope.mod_instance_id() {
            Some(instance_id) => vec![manifest
                .records
                .iter()
                .find(|record| record.instance_id == instance_id)
                .ok_or_else(|| {
                    maintenance_failure(
                        ProductErrorCode::InvalidRequest,
                        "lifecycle.mod_instance_not_found",
                        None,
                        None,
                        false,
                        RecoveryAction::NoAction,
                        BTreeMap::from([("mod_instance_id".into(), instance_id.into())]),
                        None,
                    )
                })?],
            None => manifest.records.iter().collect(),
        };
        let selected_identities: BTreeSet<&str> = selected_records
            .iter()
            .flat_map(|record| record.files.iter())
            .map(|file| file.path_identity_key.as_str())
            .collect();
        let transaction_root = workspace.transaction_root_identity().map_err(|error| {
            maintenance_failure(
                filesystem_error_code(&error),
                "lifecycle.verification_failed",
                None,
                Some(OperationPhase::Verifying),
                false,
                RecoveryAction::ResolveConflict,
                BTreeMap::new(),
                None,
            )
        })?;
        let interrupted = self
            .store()
            .interrupted_operations()
            .map_err(|error| maintenance_store_failure(error, None))?
            .into_iter()
            .filter(|operation| {
                operation.record.request.intent().installation_id == scope.installation_id()
            })
            .map(|operation| operation.record.request.operation_id().to_owned())
            .collect::<Vec<_>>();
        let claims: BTreeMap<&str, _> = manifest
            .ledger
            .claims
            .iter()
            .map(|claim| (claim.path_identity_key.as_str(), claim))
            .collect();
        let mut findings = BTreeMap::<String, FileFinding>::new();
        for claim in &manifest.ledger.claims {
            let finding =
                match workspace.observe_preflight_no_follow(&transaction_root, &claim.path) {
                    Ok(observation) => classify_observation(&observation, &transaction_root, claim),
                    Err(_) => FileFinding {
                        kind: FindingKind::ExternalChange,
                        issue: Some(VerificationIssue {
                            path: claim.path.clone(),
                            code: ISSUE_EXTERNAL_CHANGE.into(),
                            expected_sha256: Some(claim.sha256.clone()),
                            actual_sha256: None,
                        }),
                    },
                };
            findings.insert(claim.path_identity_key.clone(), finding);
        }
        for record in &manifest.records {
            for file in &record.files {
                let ownership_matches =
                    claims
                        .get(file.path_identity_key.as_str())
                        .is_some_and(|claim| {
                            claim.owners.contains(&record.instance_id)
                                && claim.path == file.path
                                && claim.sha256.eq_ignore_ascii_case(&file.expected_sha256)
                        });
                if !ownership_matches {
                    findings.insert(
                        file.path_identity_key.clone(),
                        FileFinding {
                            kind: FindingKind::OwnershipConflict,
                            issue: Some(VerificationIssue {
                                path: file.path.clone(),
                                code: ISSUE_OWNERSHIP_CONFLICT.into(),
                                expected_sha256: Some(file.expected_sha256.clone()),
                                actual_sha256: None,
                            }),
                        },
                    );
                }
            }
        }
        let manifest_after = self
            .store()
            .manifest(scope.installation_id())
            .map_err(|error| maintenance_store_failure(error, None))?;
        let manifest_changed = manifest_after.as_ref() != Some(&manifest);
        if manifest_changed {
            if let Some(claim) = manifest
                .ledger
                .claims
                .iter()
                .find(|claim| selected_identities.contains(claim.path_identity_key.as_str()))
            {
                findings.insert(
                    claim.path_identity_key.clone(),
                    FileFinding {
                        kind: FindingKind::Incomplete,
                        issue: Some(VerificationIssue {
                            path: claim.path.clone(),
                            code: ISSUE_MANIFEST_CHANGED.into(),
                            expected_sha256: Some(claim.sha256.clone()),
                            actual_sha256: None,
                        }),
                    },
                );
            }
        } else if !interrupted.is_empty() {
            if let Some(claim) = manifest
                .ledger
                .claims
                .iter()
                .find(|claim| selected_identities.contains(claim.path_identity_key.as_str()))
            {
                findings.insert(
                    claim.path_identity_key.clone(),
                    FileFinding {
                        kind: FindingKind::Incomplete,
                        issue: Some(VerificationIssue {
                            path: claim.path.clone(),
                            code: ISSUE_OPERATION_INTERRUPTED.into(),
                            expected_sha256: Some(claim.sha256.clone()),
                            actual_sha256: None,
                        }),
                    },
                );
            }
        }
        let checked_at_ms = self.store().now_ms();
        let mut scoped_issues: Vec<_> = findings
            .iter()
            .filter(|(identity, _)| selected_identities.contains(identity.as_str()))
            .filter_map(|(_, finding)| finding.issue.clone())
            .collect();
        scoped_issues.sort_by(|left, right| {
            left.path
                .cmp(&right.path)
                .then_with(|| left.code.cmp(&right.code))
        });
        let scoped_kind = findings
            .iter()
            .filter(|(identity, _)| selected_identities.contains(identity.as_str()))
            .map(|(_, finding)| finding.kind)
            .max()
            .unwrap_or(FindingKind::Healthy);
        let verification_state = match scoped_kind {
            FindingKind::Healthy => VerificationState::Healthy,
            FindingKind::Missing => VerificationState::MissingFiles,
            FindingKind::HashMismatch => VerificationState::HashMismatch,
            FindingKind::ExternalChange => VerificationState::ExternalChanges,
            FindingKind::OwnershipConflict | FindingKind::Incomplete => {
                VerificationState::Incomplete
            }
        };
        let verification = VerificationResult::new(VerificationResultPayload {
            installation_id: scope.installation_id().to_owned(),
            mod_instance_id: scope.mod_instance_id().map(str::to_owned),
            state: verification_state,
            checked_files: u64::try_from(selected_identities.len()).unwrap_or(u64::MAX),
            issues: scoped_issues,
            verified_at_ms: checked_at_ms,
        })
        .map_err(|_| maintenance_internal(None))?;
        let all_kinds: BTreeSet<_> = findings.values().map(|finding| finding.kind).collect();
        let health_state = if !interrupted.is_empty() || manifest_changed {
            GameHealthState::InterruptedOperation
        } else if all_kinds.contains(&FindingKind::OwnershipConflict) {
            GameHealthState::ConflictingOwnership
        } else if all_kinds.contains(&FindingKind::ExternalChange)
            || all_kinds.contains(&FindingKind::HashMismatch)
        {
            GameHealthState::ExternalChangesDetected
        } else if all_kinds.contains(&FindingKind::Missing) {
            GameHealthState::MissingFiles
        } else {
            GameHealthState::Healthy
        };
        let unknown_modified_files = findings
            .values()
            .filter(|finding| {
                matches!(
                    finding.kind,
                    FindingKind::HashMismatch
                        | FindingKind::ExternalChange
                        | FindingKind::OwnershipConflict
                        | FindingKind::Incomplete
                )
            })
            .count();
        let health = GameHealthReport::new(GameHealthReportPayload {
            installation_id: scope.installation_id().to_owned(),
            state: health_state,
            lifecycle_owned_files: u64::try_from(manifest.ledger.claims.len()).unwrap_or(u64::MAX),
            unknown_modified_files: u64::try_from(unknown_modified_files).unwrap_or(u64::MAX),
            interrupted_operations: interrupted,
            checked_at_ms,
        })
        .map_err(|_| maintenance_internal(None))?;
        let archive_identities = selected_records
            .into_iter()
            .map(|record| {
                let state = sources.map_or(ArchiveIdentityState::NotChecked, |catalog| {
                    match resolve_exact_source(record, catalog) {
                        Some(RepairSource::CachedArchive(_)) => {
                            ArchiveIdentityState::ExactCachedArchive
                        }
                        Some(RepairSource::ProviderArtifact(_)) => {
                            ArchiveIdentityState::ExactProviderArtifact
                        }
                        None => ArchiveIdentityState::SourceRequired,
                    }
                });
                ArchiveIdentityVerification {
                    mod_instance_id: record.instance_id.clone(),
                    expected_archive_sha256: record.archive_sha256.clone(),
                    expected_provider: record.provider.clone(),
                    state,
                }
            })
            .collect();
        Ok(MaintenanceReport {
            manifest_generation: manifest.generation(),
            verification,
            health,
            archive_identities,
        })
    }

    pub fn plan_repair<W, S>(
        &self,
        request: OperationRequest,
        workspace: &W,
        sources: &S,
    ) -> Result<RepairPlanDisposition, MaintenanceFailure>
    where
        W: LifecycleWorkspace,
        S: RepairSourceCatalog,
    {
        let operation_id = request.operation_id().to_owned();
        request
            .validate()
            .map_err(|_| maintenance_invalid(Some(&operation_id)))?;
        let intent = request.intent();
        let instance_id = intent
            .mod_instance_id
            .as_deref()
            .filter(|_| {
                intent.kind == LifecycleOperationKind::Repair
                    && intent.profile_id.is_none()
                    && intent.provider.is_some()
                    && intent.file_plan_fingerprint.is_some()
            })
            .ok_or_else(|| maintenance_invalid(Some(&operation_id)))?;
        let scope =
            VerificationScope::new(intent.installation_id.clone(), Some(instance_id.to_owned()))
                .map_err(|_| maintenance_invalid(Some(&operation_id)))?;
        let report = self.verify_installation_with_sources(&scope, workspace, sources)?;
        let manifest = self
            .store()
            .manifest(scope.installation_id())
            .map_err(|error| maintenance_store_failure(error, Some(&operation_id)))?
            .ok_or_else(|| maintenance_invalid(Some(&operation_id)))?;
        if manifest.generation() != report.manifest_generation {
            return Err(maintenance_failure(
                ProductErrorCode::ExternalModification,
                "lifecycle.maintenance_state_changed",
                Some(&operation_id),
                Some(OperationPhase::Preflight),
                true,
                RecoveryAction::Retry,
                BTreeMap::new(),
                Some(report),
            ));
        }
        let record = manifest
            .records
            .iter()
            .find(|record| record.instance_id == instance_id)
            .ok_or_else(|| maintenance_invalid(Some(&operation_id)))?;
        let request_matches_installed = intent
            .provider
            .as_ref()
            .is_some_and(|provider| same_provider_artifact_tuple(provider, &record.provider))
            && optional_hash_eq(
                intent.archive_sha256.as_deref(),
                record.archive_sha256.as_deref(),
            )
            && intent
                .file_plan_fingerprint
                .as_deref()
                .is_some_and(|fingerprint| {
                    fingerprint.eq_ignore_ascii_case(&record.file_plan_fingerprint)
                });
        if !request_matches_installed {
            return Err(maintenance_failure(
                ProductErrorCode::IdempotencyConflict,
                "lifecycle.repair_identity_conflict",
                Some(&operation_id),
                Some(OperationPhase::Preflight),
                false,
                RecoveryAction::SelectExactSource,
                BTreeMap::new(),
                Some(report),
            ));
        }
        if matches!(
            report.health.state,
            GameHealthState::ExternalChangesDetected
                | GameHealthState::ConflictingOwnership
                | GameHealthState::InterruptedOperation
        ) {
            return Err(maintenance_failure(
                ProductErrorCode::ExternalModification,
                "lifecycle.repair_external_change",
                Some(&operation_id),
                Some(OperationPhase::Preflight),
                false,
                RecoveryAction::ResolveConflict,
                BTreeMap::new(),
                Some(report),
            ));
        }
        match report.verification.state {
            VerificationState::Healthy => {
                return Ok(RepairPlanDisposition::NotNeeded(Box::new(report)))
            }
            VerificationState::MissingFiles
                if report
                    .verification
                    .issues
                    .iter()
                    .all(|issue| issue.code == ISSUE_MISSING_FILE) => {}
            VerificationState::Incomplete => {
                return Err(maintenance_failure(
                    ProductErrorCode::ConflictDetected,
                    "lifecycle.repair_ownership_conflict",
                    Some(&operation_id),
                    Some(OperationPhase::Preflight),
                    false,
                    RecoveryAction::ResolveConflict,
                    BTreeMap::new(),
                    Some(report),
                ))
            }
            _ => {
                return Err(maintenance_failure(
                    ProductErrorCode::ExternalModification,
                    "lifecycle.repair_external_change",
                    Some(&operation_id),
                    Some(OperationPhase::Preflight),
                    false,
                    RecoveryAction::ResolveConflict,
                    BTreeMap::new(),
                    Some(report),
                ))
            }
        }
        let source = resolve_exact_source(record, sources).ok_or_else(|| {
            let mut details = BTreeMap::from([("mod_instance_id".into(), instance_id.into())]);
            if let Some(hash) = &record.archive_sha256 {
                details.insert("archive_sha256".into(), hash.clone());
            }
            maintenance_failure(
                ProductErrorCode::RecoveryUnavailable,
                "lifecycle.repair_source_required",
                Some(&operation_id),
                Some(OperationPhase::Preflight),
                false,
                RecoveryAction::SelectExactSource,
                details,
                Some(report.clone()),
            )
        })?;
        let missing: BTreeSet<_> = report
            .verification
            .issues
            .iter()
            .filter(|issue| issue.code == ISSUE_MISSING_FILE)
            .map(|issue| issue.path.clone())
            .collect();
        let mut files: Vec<_> = record
            .files
            .iter()
            .filter(|file| missing.contains(&file.path))
            .map(|file| InstallFilePlan {
                path: file.path.clone(),
                path_identity_key: file.path_identity_key.clone(),
                sha256: file.expected_sha256.clone(),
                size_bytes: 0,
                expected_previous_sha256: None,
                source: source.staging_source(&file.path),
            })
            .collect();
        files.sort_by(|left, right| left.path_identity_key.cmp(&right.path_identity_key));
        if files.len() != missing.len() || files.is_empty() {
            return Err(maintenance_internal(Some(&operation_id)));
        }
        let mut report = report;
        let mut health_payload = report.health.clone().into_payload();
        health_payload.state = GameHealthState::RepairAvailable;
        report.health = GameHealthReport::new(health_payload)
            .map_err(|_| maintenance_internal(Some(&operation_id)))?;
        Ok(RepairPlanDisposition::Ready(Box::new(
            ValidatedRepairPlan {
                request,
                manifest_generation: manifest.generation(),
                source,
                files,
                report,
            },
        )))
    }

    pub fn operation_status(
        &self,
        operation_id: &str,
    ) -> Result<Option<LifecycleOperationStatus>, MaintenanceFailure> {
        if !valid_id(operation_id, 128) {
            return Err(maintenance_invalid(Some(operation_id)));
        }
        let Some(operation) = self
            .store()
            .operation_by_id(operation_id)
            .map_err(|error| maintenance_store_failure(error, Some(operation_id)))?
        else {
            return Ok(None);
        };
        let journal = self
            .store()
            .journal_by_operation(operation_id)
            .map_err(|error| maintenance_store_failure(error, Some(operation_id)))?;
        let (completed, total, current_item) = progress_counts(&operation, journal.as_ref());
        let progress = OperationProgress::new(OperationProgressPayload {
            operation_id: operation_id.to_owned(),
            installation_id: operation.request.intent().installation_id.clone(),
            kind: operation.request.intent().kind,
            state: operation.state,
            phase: operation.phase,
            completed,
            total,
            cancellable: false,
            current_item,
            updated_at_ms: journal.as_ref().map_or(operation.updated_at_ms, |journal| {
                journal.updated_at_ms.max(operation.updated_at_ms)
            }),
        })
        .map_err(|_| maintenance_internal(Some(operation_id)))?;
        Ok(Some(LifecycleOperationStatus {
            recovery_disposition: journal.as_ref().map(LifecycleJournal::recovery_disposition),
            operation,
            progress,
        }))
    }
}
