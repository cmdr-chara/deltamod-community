use super::*;
use crate::runtime_compatibility::append_bounded_log;

impl Runtime {
    /// Builds validated patch outputs in an owned temporary workspace.
    ///
    /// This API never writes, renames, or deletes a path below `game_root`. The
    /// returned value owns the workspace. Automatic pathname-based deletion is
    /// deliberately disabled: callers keep it alive until a separate lifecycle
    /// transaction has published and re-verified every artifact, then hand the
    /// retained path to the parent-owned identity-bound retention cleaner.
    pub fn stage_patch_outputs(
        &self,
        selected: &[String],
        operation_id: &str,
        emit: impl FnMut(Progress),
        cancelled: impl Fn() -> bool,
    ) -> Result<StagedPatchSet, StagingError> {
        staging::stage_patch_outputs(self, selected, operation_id, emit, cancelled)
    }

    pub fn precalc_game_hashes(
        &self,
        operation_id: &str,
        mut emit: impl FnMut(Progress),
        cancelled: impl Fn() -> bool,
    ) -> Result<HashResult, Error> {
        require_directory(&self.game_root, Error::GameUnavailable)?;
        validate_operation_id(operation_id)?;
        let mut entries = BTreeMap::<String, HashEntry>::new();
        let mut file_count = 0;
        deltamod_hash_worker::run(&self.game_root, |event| {
            if cancelled() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            match event {
                NativeHashEvent::File {
                    relative,
                    signature,
                    sha256,
                    completed,
                    total,
                } => {
                    let key = if self.platform == PatchPlatform::Win32 {
                        relative.to_lowercase()
                    } else {
                        relative.clone()
                    };
                    entries.insert(
                        key,
                        HashEntry {
                            signature: signature.clone(),
                            sha256: sha256.clone(),
                        },
                    );
                    emit(Progress {
                        operation_id: operation_id.into(),
                        phase: "hashing".into(),
                        completed: *completed,
                        total: *total,
                        current_item: Some(relative.clone()),
                        log: None,
                        percent: Some(percent(*completed, *total)),
                    });
                }
                NativeHashEvent::Done { file_count: count } => file_count = *count,
            }
            Ok(())
        })
        .map_err(|error| {
            if error.kind() == io::ErrorKind::Interrupted {
                Error::Cancelled
            } else {
                Error::Hash(error.to_string())
            }
        })?;
        atomic_hash_cache_json(
            &self.hash_cache_path,
            &HashCache {
                schema_version: 1,
                entries,
            },
        )
        .map_err(|error| Error::Hash(error.to_string()))?;
        Ok(HashResult {
            done: true,
            file_count,
        })
    }

    /// Legacy compatibility publisher. New integrations must use
    /// [`Runtime::stage_patch_outputs`] and publish through lifecycle ownership.
    pub fn patch(
        &self,
        selected: &[String],
        operation_id: &str,
        mut emit: impl FnMut(Progress),
        cancelled: impl Fn() -> bool,
    ) -> Result<PatchResult, Error> {
        validate_operation_id(operation_id)?;
        self.restore()?;
        let plan = self.build_plan(selected)?;
        if plan.operation_count == 0 {
            emit(progress_event(operation_id, "patching", 0, 0, None, None));
            return Ok(PatchResult {
                patched: true,
                log: String::new(),
                full_log: String::new(),
            });
        }
        let g3m = plan
            .patches
            .iter()
            .any(|patch| {
                matches!(
                    patch.candidate.patch_type,
                    PatchType::Xdelta | PatchType::G3mPatch
                )
            })
            .then(|| self.tool(ToolKind::G3mTool))
            .transpose()?;
        let utmt = plan
            .patches
            .iter()
            .any(|patch| patch.candidate.patch_type == PatchType::Csx)
            .then(|| self.tool(ToolKind::UndertaleModCli))
            .transpose()?;
        let staging = tempfile::Builder::new().prefix("deltamod-csx-").tempdir()?;
        let (scripts, script_log) = self.stage_scripts(
            &plan,
            staging.path(),
            utmt.as_ref(),
            operation_id,
            &mut emit,
            &cancelled,
        )?;
        validate_patch_plan(&PatchPlanRequest {
            game_root: plan.game_root.clone(),
            platform: self.platform,
            patches: plan
                .patches
                .iter()
                .map(|patch| patch.candidate.clone())
                .collect(),
        })
        .map_err(|error| Error::Plan(error.to_string()))?;
        let journal_path = plan.game_root.join(JOURNAL_NAME);
        let mut journal = new_journal();
        write_journal(&journal_path, &journal)
            .map_err(|error| Error::Transaction(error.to_string()))?;
        let result = self.commit_plan(
            &plan,
            &scripts,
            g3m.as_ref(),
            &journal_path,
            &mut journal,
            operation_id,
            &mut emit,
            &cancelled,
        );
        match result {
            Ok(commit_log) => {
                let mut full_log = script_log;
                append_bounded_log(&mut full_log, &commit_log);
                journal.state = "patched".into();
                journal.completed_at = Some(now_iso8601());
                write_journal(&journal_path, &journal)
                    .map_err(|error| Error::Transaction(error.to_string()))?;
                Ok(PatchResult {
                    patched: true,
                    log: String::new(),
                    full_log,
                })
            }
            Err(error) => {
                let restore_error = restore(&plan.game_root, &journal_path, &mut journal).err();
                if let Some(restore_error) = restore_error {
                    return Err(Error::Transaction(format!(
                        "{error}; rollback failed: {restore_error}"
                    )));
                }
                Err(error)
            }
        }
    }

    pub fn patch_and_run(
        &self,
        selected: &[String],
        operation_id: &str,
        lifecycle: &LifecycleStorageRoots,
        game: &GameRuntime,
        emit: impl FnMut(Progress),
        cancelled: impl Fn() -> bool,
    ) -> Result<PatchResult, Error> {
        // Reserve before staging/publication, not after another launch may have
        // started using the installation. RAII releases on validation/cancel errors.
        let mut launch = game
            .reserve_launch()
            .map_err(|error| Error::Launch(error.to_string()))?;
        let result = self.patch_staged_lifecycle(
            selected,
            operation_id,
            &lifecycle.store,
            &lifecycle.workspace,
            emit,
            cancelled,
        )?;
        let disposition = launch.launch().map_err(|error| {
            // A failed observer must not restore while an unreaped game may still
            // be reading patched files. The durable generation remains available.
            if game.is_running() {
                return Error::Launch(format!("{error}. Game lifetime is unknown; close the game before recovering its files."));
            }
            match self.uninstall_active_patch_set(operation_id, &lifecycle.store, &lifecycle.workspace) {
                Ok(_) => Error::Launch(error.to_string()),
                Err(recovery) => Error::Launch(format!("{error}. Recovery requires attention: {recovery}")),
            }
        })?;
        if disposition == LaunchDisposition::SteamHandoff {
            // Steam opens asynchronously. Its URI handler exiting does not mean
            // the game exited. Keep the durable recovery generation installed.
            return Ok(result);
        }
        // GameRuntime owns and reaps the child; keeping this operation alive ensures
        // the lifecycle recovery generation restores originals after exit.
        while game.is_running() {
            thread::sleep(Duration::from_millis(50));
        }
        let startup_recovery_id = format!(
            "patch-startup-{}",
            &sha2_digest(operation_id.as_bytes())[..32]
        );
        self.uninstall_active_patch_set(
            &startup_recovery_id,
            &lifecycle.store,
            &lifecycle.workspace,
        )?;
        Ok(result)
    }
}
