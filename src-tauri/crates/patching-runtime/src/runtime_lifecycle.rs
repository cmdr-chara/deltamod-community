use super::*;

impl Runtime {
    #[cfg(any(unix, windows))]
    pub fn recover_startup_lifecycle(
        &self,
        lifecycle: &LifecycleStorageRoots,
    ) -> Result<usize, Error> {
        if !self.game_root.is_dir() {
            return Ok(0);
        }
        fs::create_dir_all(&lifecycle.store)?;
        fs::create_dir_all(&lifecycle.workspace)?;
        let (store, mut workspace, installation_id) =
            self.open_lifecycle_context(&lifecycle.store, &lifecycle.workspace)?;
        let mut runtime = ReleaseARuntime::new(store);
        let outcomes = runtime.recover_startup_installation(
            &format!("patch-startup-{}", std::process::id()),
            &installation_id,
            now_millis() as u64,
            5 * 60 * 1_000,
            |operation| {
                format!(
                    "patch-startup-lease-{}",
                    &sha2_digest(operation.request.operation_id().as_bytes())[..32]
                )
            },
            &mut workspace,
        );
        let mut recovered = 0;
        let mut active = false;
        for outcome in outcomes {
            match outcome {
                StartupRecoveryOutcome::Recovered { .. } => recovered += 1,
                StartupRecoveryOutcome::Active { .. } => active = true,
                StartupRecoveryOutcome::Blocked { .. }
                | StartupRecoveryOutcome::StoreBlocked { .. } => {
                    return Err(Error::Transaction("startup recovery blocked".into()));
                }
            }
        }
        if active {
            return Ok(recovered);
        }
        // Startup can recover more than one patch session for this installation.
        // Reusing an old successful operation would only replay that result.
        // Check durable history as well as adding a nonce: PIDs, wall clocks,
        // and process-local counters can all repeat across later launches.
        let operation_id = loop {
            let nonce = format!(
                "{installation_id}\0{}\0{}\0{}",
                now_millis(),
                std::process::id(),
                TRANSACTION_SEQUENCE.fetch_add(1, Ordering::Relaxed),
            );
            let candidate = format!("patch-startup-{}", &sha2_digest(nonce.as_bytes())[..32]);
            if runtime
                .store()
                .operation_by_id(&lifecycle_restore_operation_id(&candidate))
                .map_err(|error| Error::Transaction(error.to_string()))?
                .is_none()
            {
                break candidate;
            }
        };
        self.uninstall_active_patch_set(&operation_id, &lifecycle.store, &lifecycle.workspace)?;
        Ok(recovered)
    }

    #[cfg(not(any(unix, windows)))]
    pub fn recover_startup_lifecycle(
        &self,
        _lifecycle: &LifecycleStorageRoots,
    ) -> Result<usize, Error> {
        Err(Error::LifecycleBoundaryUnavailable)
    }

    #[cfg(any(unix, windows))]
    pub(super) fn patch_staged_lifecycle(
        &self,
        selected: &[String],
        operation_id: &str,
        lifecycle_store_root: &Path,
        lifecycle_workspace_root: &Path,
        mut emit: impl FnMut(Progress),
        cancelled: impl Fn() -> bool,
    ) -> Result<PatchResult, Error> {
        self.restore()?;
        fs::create_dir_all(lifecycle_store_root)?;
        fs::create_dir_all(lifecycle_workspace_root)?;
        self.uninstall_active_patch_set(
            operation_id,
            lifecycle_store_root,
            lifecycle_workspace_root,
        )?;
        let staged = self
            .stage_patch_outputs(selected, operation_id, &mut emit, &cancelled)
            .map_err(|error| Error::Staging(error.to_string()))?;
        staged
            .verify()
            .map_err(|error| Error::Staging(error.to_string()))?;
        if staged.artifacts().is_empty() {
            staged
                .discard_verified()
                .map_err(|error| Error::Staging(error.to_string()))?;
            return Ok(PatchResult {
                patched: true,
                log: String::new(),
                full_log: String::new(),
            });
        }
        let (store, mut workspace, installation_id) =
            self.open_lifecycle_context(lifecycle_store_root, lifecycle_workspace_root)?;
        let existing = store
            .manifest(&installation_id)
            .map_err(|error| Error::Transaction(error.to_string()))?
            .and_then(|manifest| {
                manifest
                    .records
                    .into_iter()
                    .find(|record| record.instance_id == "active-patch-set")
            });
        if existing
            .as_ref()
            .is_some_and(|record| record.version.as_deref() != Some("baseline"))
        {
            return Err(Error::Transaction(
                "patch baseline recovery incomplete".into(),
            ));
        }
        // A leftover that was previously introduced by a patch is not a newly
        // discovered original. Leave it untouched for explicit recovery/review.
        let previously_created = store
            .journals()
            .map_err(|error| Error::Transaction(error.to_string()))?
            .into_iter()
            .filter(|journal| {
                journal.installation_id == installation_id
                    && matches!(
                        journal.operation,
                        LifecycleOperationKind::Install | LifecycleOperationKind::Update
                    )
            })
            .flat_map(|journal| journal.into_payload().mutations)
            .filter(|mutation| {
                mutation.action == MutationAction::Create && mutation.previous_sha256.is_none()
            })
            .map(|mutation| mutation.path_identity_key)
            .collect::<std::collections::BTreeSet<_>>();

        let mut runtime = ReleaseARuntime::new(store);
        let mut files = BTreeMap::new();
        let mut baseline_files = BTreeMap::new();
        if let Some(record) = &existing {
            for (index, file) in record.files.iter().enumerate() {
                let original = inspect_relative_regular_file(
                    &self.game_root,
                    Path::new(file.path.as_str()),
                    MAX_STAGED_ARTIFACT_BYTES,
                )
                .map_err(|error| Error::Transaction(error.to_string()))?;
                if !original
                    .sha256()
                    .eq_ignore_ascii_case(&file.expected_sha256)
                {
                    return Err(Error::Transaction("external_modification".into()));
                }
                let source_id = format!("patch-baseline-existing-{index:08}");
                workspace
                    .register_artifact_source(&source_id, &self.game_root.join(file.path.as_str()))
                    .map_err(|error| Error::Transaction(error.to_string()))?;
                baseline_files.insert(
                    file.path_identity_key.clone(),
                    InstallFilePlan {
                        path: file.path.clone(),
                        path_identity_key: file.path_identity_key.clone(),
                        sha256: file.expected_sha256.clone(),
                        size_bytes: original.size(),
                        expected_previous_sha256: None,
                        source: StagingSource::Artifact { source_id },
                    },
                );
            }
        }
        let previous_baseline_count = baseline_files.len();
        for (index, artifact) in staged.artifacts().iter().enumerate() {
            let source_id = format!("patch-artifact-{index:08}");
            workspace
                .register_artifact_source(&source_id, artifact.path())
                .map_err(|error| Error::Transaction(error.to_string()))?;
            let path = ValidatedRelativePath::parse(artifact.target().relative_path())
                .map_err(|_| Error::InvalidTarget)?;
            let path_key = lifecycle_path_key(path.as_str(), self.platform);
            if let Some(original) = baseline_files.get(&path_key) {
                if original.path != path
                    || !artifact
                        .expected_target_sha256()
                        .is_some_and(|hash| hash.eq_ignore_ascii_case(&original.sha256))
                {
                    return Err(Error::Transaction("external_modification".into()));
                }
            } else if let Some(expected) = artifact.expected_target_sha256() {
                if previously_created.contains(&path_key) {
                    return Err(Error::Transaction(
                        "a previously added patch target still exists; refusing to adopt it as an original".into(),
                    ));
                }
                // First touch adopts only the exact pre-patch bytes witnessed
                // by staging. Existing baseline hashes are never refreshed.
                let original = inspect_relative_regular_file(
                    &self.game_root,
                    Path::new(path.as_str()),
                    MAX_STAGED_ARTIFACT_BYTES,
                )
                .map_err(|error| Error::Transaction(error.to_string()))?;
                if !original.sha256().eq_ignore_ascii_case(expected) {
                    return Err(Error::Transaction("external_modification".into()));
                }
                let baseline_source_id = format!("patch-baseline-new-{index:08}");
                workspace
                    .register_artifact_source(
                        &baseline_source_id,
                        &self.game_root.join(path.as_str()),
                    )
                    .map_err(|error| Error::Transaction(error.to_string()))?;
                baseline_files.insert(
                    path_key.clone(),
                    InstallFilePlan {
                        path: path.clone(),
                        path_identity_key: path_key.clone(),
                        sha256: expected.to_owned(),
                        size_bytes: original.size(),
                        expected_previous_sha256: Some(expected.to_owned()),
                        source: StagingSource::Artifact {
                            source_id: baseline_source_id,
                        },
                    },
                );
            }
            files.insert(
                path_key.clone(),
                InstallFilePlan {
                    path,
                    path_identity_key: path_key,
                    sha256: artifact.sha256().to_owned(),
                    size_bytes: artifact.size(),
                    expected_previous_sha256: None,
                    source: StagingSource::Artifact { source_id },
                },
            );
        }
        let provider = local_patch_provider()?;
        let baseline_extended = baseline_files.len() > previous_baseline_count;
        // Retained originals omitted by this selection remain owned and present.
        // Only this session's added files disappear when its generation restores.
        for (key, original) in &baseline_files {
            files.entry(key.clone()).or_insert_with(|| {
                let mut original = original.clone();
                original.expected_previous_sha256 = None;
                original
            });
        }
        let files = files.into_values().collect::<Vec<_>>();
        if baseline_extended {
            check_cancel(&cancelled)?;
            let baseline_files = baseline_files.into_values().collect::<Vec<_>>();
            let baseline_operation = format!(
                "patch-baseline-{}",
                &sha2_digest(operation_id.as_bytes())[..32]
            );
            let baseline_request = OperationRequest::new(
                &baseline_operation,
                &baseline_operation,
                OperationIntent {
                    installation_id: installation_id.clone(),
                    kind: if existing.is_some() {
                        LifecycleOperationKind::Update
                    } else {
                        LifecycleOperationKind::Install
                    },
                    mod_instance_id: Some("active-patch-set".into()),
                    provider: Some(provider.clone()),
                    archive_sha256: None,
                    file_plan_fingerprint: Some(file_plan_fingerprint(&baseline_files)),
                    profile_id: None,
                },
            )
            .map_err(|error| Error::Transaction(error.to_string()))?;
            let baseline_plan = ValidatedInstallPlan::new(
                baseline_request,
                InstallMetadata {
                    instance_id: "active-patch-set".into(),
                    mod_id: "active-patch-set".into(),
                    display_name: "Patch session baseline".into(),
                    version: Some("baseline".into()),
                    provider: provider.clone(),
                    archive_sha256: None,
                },
                baseline_files,
            )
            .map_err(|error| Error::Transaction(error.to_string()))?;
            let identity = lifecycle_identity(&baseline_operation, "adopt");
            let outcome = if existing.is_some() {
                runtime.update(baseline_plan, identity, &mut workspace)
            } else {
                runtime.install(baseline_plan, identity, &mut workspace)
            };
            require_lifecycle_success(outcome)?;
        }
        // Adoption is manifest-only. Recheck the staging identities after it,
        // then let lifecycle publication enforce its own no-follow/hash CAS.
        staged
            .verify()
            .map_err(|error| Error::Staging(error.to_string()))?;
        check_cancel(&cancelled)?;
        let is_update = existing.is_some() || baseline_extended;
        let kind = if is_update {
            LifecycleOperationKind::Update
        } else {
            LifecycleOperationKind::Install
        };
        let intent = OperationIntent {
            installation_id,
            kind,
            mod_instance_id: Some("active-patch-set".into()),
            provider: Some(provider.clone()),
            archive_sha256: None,
            file_plan_fingerprint: Some(file_plan_fingerprint(&files)),
            profile_id: None,
        };
        let request = OperationRequest::new(operation_id, operation_id, intent)
            .map_err(|error| Error::Transaction(error.to_string()))?;
        let plan = ValidatedInstallPlan::new(
            request,
            InstallMetadata {
                instance_id: "active-patch-set".into(),
                mod_id: "active-patch-set".into(),
                display_name: "Active patch set".into(),
                version: Some(operation_id.into()),
                provider,
                archive_sha256: None,
            },
            files,
        )
        .map_err(|error| Error::Transaction(error.to_string()))?;
        let identity = lifecycle_identity(operation_id, "apply");
        let outcome = if is_update {
            runtime.update(plan, identity, &mut workspace)
        } else {
            runtime.install(plan, identity, &mut workspace)
        };
        require_lifecycle_success(outcome)?;
        self.reseal_mac_bundle();
        staged
            .discard_verified()
            .map_err(|error| Error::Staging(error.to_string()))?;
        emit(progress_event(operation_id, "patching", 1, 1, None, None));
        Ok(PatchResult {
            patched: true,
            log: String::new(),
            full_log: String::new(),
        })
    }

    #[cfg(not(any(unix, windows)))]
    pub(super) fn patch_staged_lifecycle(
        &self,
        _selected: &[String],
        _operation_id: &str,
        _lifecycle_store_root: &Path,
        _lifecycle_workspace_root: &Path,
        _emit: impl FnMut(Progress),
        _cancelled: impl Fn() -> bool,
    ) -> Result<PatchResult, Error> {
        Err(Error::LifecycleBoundaryUnavailable)
    }

    #[cfg(any(unix, windows))]
    pub(super) fn open_lifecycle_context(
        &self,
        store_root: &Path,
        workspace_root: &Path,
    ) -> Result<(DurableLifecycleStore, OsLifecycleWorkspace, String), Error> {
        let store = DurableLifecycleStore::open(store_root)
            .map_err(|error| Error::Transaction(error.to_string()))?;
        let workspace =
            OsLifecycleWorkspace::open(self.game_root.clone(), workspace_root.to_owned())
                .map_err(|error| Error::Transaction(error.to_string()))?;
        let installation_id = lifecycle_installation_id(&self.game_root, self.platform);
        #[cfg(unix)]
        let (mut workspace, mut installation_id) = (workspace, installation_id);
        #[cfg(unix)]
        if self.platform == PatchPlatform::Darwin {
            use std::os::unix::fs::MetadataExt as _;
            let canonical = fs::canonicalize(&self.game_root)?;
            let metadata = fs::metadata(&canonical)?;
            let current_legacy_id =
                unix_installation_id(&canonical, Some(metadata.dev()), Some(metadata.ino()));
            let journals = store
                .journals()
                .map_err(|error| Error::Transaction(error.to_string()))?;
            let mut matching = Vec::new();
            let mut identities = std::collections::BTreeSet::new();
            for known_id in [&installation_id, &current_legacy_id] {
                if store
                    .manifest(known_id)
                    .map_err(|error| Error::Transaction(error.to_string()))?
                    .is_some()
                {
                    identities.insert(known_id.clone());
                }
            }
            for interrupted in store
                .interrupted_operations()
                .map_err(|error| Error::Transaction(error.to_string()))?
            {
                let id = &interrupted.record.request.intent().installation_id;
                if id == &installation_id || id == &current_legacy_id {
                    identities.insert(id.clone());
                }
            }
            for journal in journals {
                if !workspace.matches_persisted_transaction_root(&journal.transaction_root) {
                    continue;
                }
                let legacy_id = journal
                    .transaction_root
                    .volume_id
                    .parse::<u64>()
                    .ok()
                    .zip(journal.transaction_root.file_id.parse::<u64>().ok())
                    .map(|(device, inode)| {
                        unix_installation_id(&canonical, Some(device), Some(inode))
                    });
                if journal.installation_id == installation_id
                    || journal.installation_id == current_legacy_id
                    || legacy_id.as_deref() == Some(journal.installation_id.as_str())
                {
                    identities.insert(journal.installation_id.clone());
                    matching.push(journal);
                }
            }
            if identities.len() > 1 {
                return Err(Error::Transaction(
                    "multiple recovery identities for this game; refusing to adopt a new baseline"
                        .into(),
                ));
            }
            if let Some(existing) = identities.into_iter().next() {
                installation_id = existing;
                let recorded_root = match matching.first() {
                    Some(journal) => journal.transaction_root.clone(),
                    None => {
                        let mut root = workspace
                            .transaction_root_identity()
                            .map_err(|error| Error::Transaction(error.to_string()))?;
                        if installation_id == current_legacy_id {
                            // An identical-file baseline can commit without a
                            // journal. Keep the boot's legacy volume witness in
                            // future journals so this key survives later boots.
                            root.volume_id = metadata.dev().to_string();
                        }
                        root
                    }
                };
                workspace
                    .bind_persisted_roots(&recorded_root, &matching)
                    .map_err(|error| Error::Transaction(error.to_string()))?;
            }
        }
        Ok((store, workspace, installation_id))
    }

    #[cfg(any(unix, windows))]
    pub(super) fn uninstall_active_patch_set(
        &self,
        operation_id: &str,
        lifecycle_store_root: &Path,
        lifecycle_workspace_root: &Path,
    ) -> Result<(), Error> {
        let (store, mut workspace, installation_id) =
            self.open_lifecycle_context(lifecycle_store_root, lifecycle_workspace_root)?;
        let installed_version = store
            .manifest(&installation_id)
            .map_err(|error| Error::Transaction(error.to_string()))?
            .and_then(|manifest| {
                manifest
                    .records
                    .into_iter()
                    .find(|record| record.instance_id == "active-patch-set")
                    .and_then(|record| record.version.clone())
            });
        let Some(installed_version) = installed_version else {
            return Ok(());
        };
        if installed_version == "baseline" {
            return Ok(());
        }
        let mut runtime = ReleaseARuntime::new(store);
        let restore_operation = lifecycle_restore_operation_id(operation_id);
        let request = OperationRequest::new(
            &restore_operation,
            &restore_operation,
            OperationIntent {
                installation_id,
                kind: LifecycleOperationKind::Recover,
                mod_instance_id: None,
                provider: None,
                archive_sha256: None,
                file_plan_fingerprint: None,
                profile_id: None,
            },
        )
        .map_err(|error| Error::Transaction(error.to_string()))?;
        require_lifecycle_success(runtime.restore_last_working_state(
            request,
            lifecycle_identity(&restore_operation, "restore"),
            &mut workspace,
        ))?;
        self.reseal_mac_bundle();
        Ok(())
    }

    /// Re-signs the macOS game bundle after its resources were replaced or
    /// restored. Signing failure is logged rather than blocking play: the
    /// published files are already durable and recoverable.
    pub(super) fn reseal_mac_bundle(&self) {
        if self.platform != PatchPlatform::Darwin {
            return;
        }
        let Some(bundle) = self
            .definition
            .content_root
            .as_deref()
            .and_then(|root| mac_bundle::bundle_of(&self.game_root, root))
            .filter(|bundle| bundle.is_dir())
        else {
            return;
        };
        if let Err(error) = mac_bundle::reseal(&bundle) {
            eprintln!("[mac] {error}");
        }
    }

    #[cfg(not(any(unix, windows)))]
    pub(super) fn uninstall_active_patch_set(
        &self,
        _operation_id: &str,
        _lifecycle_store_root: &Path,
        _lifecycle_workspace_root: &Path,
    ) -> Result<(), Error> {
        Err(Error::LifecycleBoundaryUnavailable)
    }
}
