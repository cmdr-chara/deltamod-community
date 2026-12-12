use super::*;
use deltamod_tools_runtime::{copy_relative_regular_file_verified, VerifiedFile};

fn remove_linked_publish_race(target: &Path) {
    if fs::symlink_metadata(target)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        let _ = fs::remove_file(target);
    }
}

fn copy_exclusive_verified(
    source_root: &Path,
    relative_source: &Path,
    target: &Path,
    expected_sha256: Option<&str>,
) -> Result<VerifiedFile, Error> {
    let copied = match copy_relative_regular_file_verified(
        source_root,
        relative_source,
        target,
        MAX_STAGED_ARTIFACT_BYTES,
    ) {
        Ok(copied) => copied,
        Err(error) => {
            remove_linked_publish_race(target);
            return Err(Error::Transaction(error.to_string()));
        }
    };
    if expected_sha256.is_some_and(|expected| copied.sha256() != expected) {
        return Err(Error::Transaction(
            "published output failed verification".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let mode = fs::symlink_metadata(source_root.join(relative_source))?
            .permissions()
            .mode()
            & 0o777;
        fs::set_permissions(target, fs::Permissions::from_mode(mode))?;
    }
    Ok(copied)
}

fn copy_absolute_exclusive_verified(
    source: &Path,
    target: &Path,
    expected_sha256: Option<&str>,
) -> Result<VerifiedFile, Error> {
    let parent = source.parent().ok_or(Error::InvalidTarget)?;
    let name = source.file_name().ok_or(Error::InvalidTarget)?;
    copy_exclusive_verified(parent, Path::new(name), target, expected_sha256)
}

struct PrivateG3mOutput {
    _scratch: TempDir,
    path: PathBuf,
    size: u64,
    sha256: String,
    log: ToolOutput,
}

fn g3m_data_extension(target: &Path) -> &'static str {
    match target
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("ios") => "ios",
        Some("unx") => "unx",
        Some("droid") => "droid",
        _ => "win",
    }
}

fn run_g3m_private_group(
    tool: &ToolPath,
    base_root: &Path,
    base_relative: &Path,
    patches: &[&Patch],
    cancelled: &impl Fn() -> bool,
) -> Result<PrivateG3mOutput, Error> {
    let scratch = tempfile::Builder::new().prefix("deltamod-g3m-").tempdir()?;
    let data_extension = g3m_data_extension(base_relative);
    let base_copy = scratch.path().join(format!("base.{data_extension}"));
    copy_exclusive_verified(base_root, base_relative, &base_copy, None)?;

    let mut patch_copies = Vec::with_capacity(patches.len());
    for (index, patch) in patches.iter().enumerate() {
        let relative =
            checked_relative(&patch.candidate.patch).map_err(|_| Error::InvalidTarget)?;
        if patch.candidate.mod_root.join(&relative) != patch.source {
            return Err(Error::Plan(format!(
                "Patch source \"{}\" changed after approval",
                patch.candidate.patch
            )));
        }
        let extension = match patch.candidate.patch_type {
            PatchType::G3mPatch => "g3mpatch",
            _ => "xdelta",
        };
        let copy = scratch.path().join(format!("patch-{index:03}.{extension}"));
        copy_exclusive_verified(
            &patch.candidate.mod_root,
            &relative,
            &copy,
            Some(&patch.source_sha256),
        )?;
        patch_copies.push(copy);
    }

    let output = scratch.path().join(format!("output.{data_extension}"));
    let spec = match patch_copies.as_slice() {
        [single] => g3m_apply(tool, scratch.path(), &base_copy, single, &output),
        many => g3m_merge(tool, scratch.path(), &base_copy, many, &output),
    };
    let log = run_tool(&spec, cancelled)?;
    let inspected = inspect_regular_file(&output, MAX_STAGED_ARTIFACT_BYTES)
        .map_err(|error| Error::Tool(error.to_string()))?;
    Ok(PrivateG3mOutput {
        _scratch: scratch,
        path: output,
        size: inspected.size(),
        sha256: inspected.sha256().to_owned(),
        log,
    })
}

pub(crate) const MAX_FULL_LOG_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const FULL_LOG_TRUNCATED_NOTICE: &str = "\n[Patch diagnostics truncated]\n";

pub(crate) fn account_output_size(remaining: &mut u64, size: u64) -> Result<(), Error> {
    if size > *remaining {
        return Err(Error::Tool(
            "Patch outputs exceed the supported total size limit".into(),
        ));
    }
    *remaining -= size;
    Ok(())
}

pub(crate) fn append_bounded_log(log: &mut String, message: &str) {
    if log.ends_with(FULL_LOG_TRUNCATED_NOTICE) {
        return;
    }
    let content_limit = MAX_FULL_LOG_BYTES - FULL_LOG_TRUNCATED_NOTICE.len();
    if log.len() >= content_limit {
        log.push_str(FULL_LOG_TRUNCATED_NOTICE);
        return;
    }
    let remaining = content_limit - log.len();
    if message.len() <= remaining {
        log.push_str(message);
        return;
    }
    let mut end = remaining;
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    log.push_str(&message[..end]);
    log.push_str(FULL_LOG_TRUNCATED_NOTICE);
}

impl Runtime {
    /// Migration bridge for the Tauri shell: output construction and approval
    /// use the hardened staging path (G3MTool runs only on private copies),
    /// while the existing journal remains the temporary publisher/rollback
    /// adapter. UndertaleModCli scripts still fail closed.
    pub fn patch_staged_compatibility(
        &self,
        selected: &[String],
        operation_id: &str,
        mut emit: impl FnMut(Progress),
        cancelled: impl Fn() -> bool,
    ) -> Result<PatchResult, Error> {
        self.restore()?;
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
            emit(progress_event(operation_id, "patching", 0, 0, None, None));
            return Ok(PatchResult {
                patched: true,
                log: String::new(),
                full_log: String::new(),
            });
        }

        let journal_path = self.game_root.join(JOURNAL_NAME);
        let mut journal = new_journal();
        if let Err(error) = write_journal(&journal_path, &journal) {
            let _ = staged.discard_verified();
            return Err(Error::Transaction(error.to_string()));
        }
        let result = self.commit_staged_compatibility(
            &staged,
            &journal_path,
            &mut journal,
            operation_id,
            &mut emit,
            &cancelled,
        );
        match result {
            Ok(()) => {
                journal.state = "patched".into();
                journal.completed_at = Some(now_iso8601());
                if let Err(error) = write_journal(&journal_path, &journal) {
                    let restore_error = restore(&self.game_root, &journal_path, &mut journal).err();
                    let _ = staged.discard_verified();
                    return Err(Error::Transaction(match restore_error {
                        Some(restore_error) => {
                            format!("{error}; rollback failed: {restore_error}")
                        }
                        None => error.to_string(),
                    }));
                }
                if let Err(error) = staged.discard_verified() {
                    let restore_error = restore(&self.game_root, &journal_path, &mut journal).err();
                    return Err(Error::Transaction(match restore_error {
                        Some(restore_error) => {
                            format!("{error}; rollback failed: {restore_error}")
                        }
                        None => error.to_string(),
                    }));
                }
                Ok(PatchResult {
                    patched: true,
                    log: String::new(),
                    full_log: String::new(),
                })
            }
            Err(error) => {
                let restore_error = restore(&self.game_root, &journal_path, &mut journal).err();
                let _ = staged.discard_verified();
                if let Some(restore_error) = restore_error {
                    Err(Error::Transaction(format!(
                        "{error}; rollback failed: {restore_error}"
                    )))
                } else {
                    Err(error)
                }
            }
        }
    }

    pub(super) fn commit_staged_compatibility(
        &self,
        staged: &StagedPatchSet,
        journal_path: &Path,
        journal: &mut Journal,
        operation_id: &str,
        emit: &mut impl FnMut(Progress),
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), Error> {
        let total = staged.artifacts().len();
        for (index, artifact) in staged.artifacts().iter().enumerate() {
            check_cancel(cancelled)?;
            let relative = checked_relative(artifact.target().relative_path())
                .map_err(|_| Error::InvalidTarget)?;
            let destination = self.game_root.join(&relative);
            backup(
                &self.game_root,
                journal_path,
                journal,
                artifact.target().relative_path(),
            )
            .map_err(|error| Error::Transaction(error.to_string()))?;
            let source = inspect_regular_file(artifact.path(), MAX_STAGED_ARTIFACT_BYTES)
                .map_err(|error| Error::Staging(error.to_string()))?;
            if source.sha256() != artifact.sha256() || source.size() != artifact.size() {
                return Err(Error::Staging("staged artifact changed".into()));
            }
            copy_absolute_exclusive_verified(
                artifact.path(),
                &destination,
                Some(artifact.sha256()),
            )?;
            emit(progress_event(
                operation_id,
                "patching",
                index + 1,
                total,
                Some(artifact.target().relative_path().to_owned()),
                None,
            ));
        }
        Ok(())
    }

    pub(super) fn tool(&self, kind: ToolKind) -> Result<ToolPath, Error> {
        let path = kind
            .packaged_path(&self.tools_root, &self.platform_name, &self.arch)
            .map_err(|error| Error::Tool(error.to_string()))?;
        #[cfg(test)]
        return deltamod_tools_runtime::verify_tool(&path, kind, None)
            .map_err(|error| Error::Tool(error.to_string()));
        #[cfg(not(test))]
        deltamod_tools_runtime::verify_packaged_tool(&path, kind, &self.platform_name, &self.arch)
            .map_err(|error| Error::Tool(error.to_string()))
    }

    pub(super) fn stage_scripts(
        &self,
        plan: &PatchPlan,
        staging: &Path,
        tool: Option<&ToolPath>,
        operation_id: &str,
        emit: &mut impl FnMut(Progress),
        cancelled: &impl Fn() -> bool,
    ) -> Result<(HashMap<String, PathBuf>, String), Error> {
        let groups = grouped(plan, PatchType::Csx);
        let total = groups.len();
        let mut outputs = HashMap::new();
        let mut full_log = String::new();
        for (index, (target, patches)) in groups.into_iter().enumerate() {
            check_cancel(cancelled)?;
            let tool = tool.ok_or_else(|| Error::Tool("UndertaleModCli is missing".into()))?;
            let input = staging.join(format!("input-{index}"));
            let output = staging.join(format!("output-{index}"));
            copy_exclusive_verified(
                &plan.game_root,
                Path::new(&checked_relative(&target).map_err(|_| Error::InvalidTarget)?),
                &input,
                None,
            )?;
            let mut snapshots = HashMap::<PathBuf, TempDir>::new();
            let mut staged = Vec::new();
            for patch in &patches {
                if !snapshots.contains_key(&patch.candidate.mod_root) {
                    let snapshot = tempfile::Builder::new()
                        .prefix("mod-")
                        .tempdir_in(staging)?;
                    copy_tree(&patch.candidate.mod_root, snapshot.path())?;
                    if tree_sha256(snapshot.path())?
                        != patch
                            .mod_tree_sha256
                            .as_deref()
                            .ok_or_else(|| Error::Plan("CSX snapshot was not approved".into()))?
                    {
                        return Err(Error::Plan(format!(
                            "Mod resources for CSX patch \"{}\" changed after approval",
                            patch.candidate.patch
                        )));
                    }
                    snapshots.insert(patch.candidate.mod_root.clone(), snapshot);
                }
                let relative =
                    checked_relative(&patch.candidate.patch).map_err(|_| Error::InvalidTarget)?;
                staged.push(snapshots[&patch.candidate.mod_root].path().join(relative));
            }
            emit(progress_event(
                operation_id,
                "scripts",
                index,
                total,
                Some(target.clone()),
                None,
            ));
            let tool_log = run_tool(
                &undertale_mod_cli(tool, &input, &output, &staged),
                cancelled,
            )?;
            append_bounded_log(
                &mut full_log,
                &tool_log.prefixed_log("[UTMT] ", "[UTMT/STDERR] "),
            );
            let combined_log = tool_log.combined();
            if !combined_log.is_empty() {
                emit(progress_event(
                    operation_id,
                    "scripts",
                    index,
                    total,
                    Some(target.clone()),
                    Some(format!("[UTMT] {combined_log}")),
                ));
            }
            inspect_regular_file_size(&output, MAX_STAGED_ARTIFACT_BYTES)
                .map_err(|error| Error::Tool(error.to_string()))?;
            outputs.insert(target, output);
        }
        Ok((outputs, full_log))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn commit_plan(
        &self,
        plan: &PatchPlan,
        scripts: &HashMap<String, PathBuf>,
        g3m: Option<&ToolPath>,
        journal_path: &Path,
        journal: &mut Journal,
        operation_id: &str,
        emit: &mut impl FnMut(Progress),
        cancelled: &impl Fn() -> bool,
    ) -> Result<String, Error> {
        let mut completed = 0;
        let mut full_log = String::new();
        let mut remaining_output_bytes = MAX_STAGED_TOTAL_BYTES;
        for patch in plan.patches.iter().filter(|patch| {
            matches!(
                patch.candidate.patch_type,
                PatchType::Override | PatchType::Copy
            )
        }) {
            check_cancel(cancelled)?;
            verify_approved_source(patch)?;
            backup_target(plan, patch, journal_path, journal)?;
            let copied = copy_exclusive_verified(
                &patch.candidate.mod_root,
                Path::new(
                    &checked_relative(&patch.candidate.patch).map_err(|_| Error::InvalidTarget)?,
                ),
                &patch.target,
                Some(&patch.source_sha256),
            )?;
            account_output_size(&mut remaining_output_bytes, copied.size())?;
            completed += 1;
            emit(progress_event(
                operation_id,
                "patching",
                completed,
                plan.operation_count,
                Some(patch.candidate.to.clone()),
                None,
            ));
        }
        for (target, patches) in grouped_merges(plan) {
            check_cancel(cancelled)?;
            let patch = &patches[0];
            for patch in &patches {
                verify_approved_source(patch)?;
            }
            let base_candidate = patches
                .iter()
                .find(|patch| patch.candidate.patch_type == PatchType::Xdelta)
                .unwrap_or(patch);
            let base = staging::base_file(self, &base_candidate.candidate)
                .map_err(|error| Error::Staging(error.to_string()))?;
            backup_target(plan, patch, journal_path, journal)?;
            let backup_root = plan
                .game_root
                .join(".deltamod-community-patch-backups")
                .join(&journal.transaction_id);
            let mapped_relative = checked_relative(&patch.candidate.mapped_target)
                .map_err(|_| Error::InvalidTarget)?;
            let (base_root, base_relative) =
                if matches!(&base.source, staging::BaseSource::Reference) {
                    (base.root, base.relative)
                } else {
                    (backup_root, mapped_relative)
                };
            let tool = g3m.ok_or_else(|| Error::Tool("G3MTool is missing".into()))?;
            let produced =
                run_g3m_private_group(tool, &base_root, &base_relative, &patches, cancelled)?;
            account_output_size(&mut remaining_output_bytes, produced.size)?;
            copy_absolute_exclusive_verified(
                &produced.path,
                &patch.target,
                Some(&produced.sha256),
            )?;
            let output = produced.log;
            let combined_log = output.combined();
            let event_output =
                (!combined_log.is_empty()).then(|| format!("[G3MTOOL] {combined_log}"));
            append_bounded_log(
                &mut full_log,
                &output.prefixed_log("[G3MTOOL] ", "[G3MTOOL/STDERR] "),
            );
            completed += 1;
            emit(progress_event(
                operation_id,
                "patching",
                completed,
                plan.operation_count,
                Some(target),
                event_output,
            ));
        }
        for (target, patches) in grouped(plan, PatchType::Csx) {
            check_cancel(cancelled)?;
            let patch = &patches[0];
            backup_target(plan, patch, journal_path, journal)?;
            let output = scripts
                .get(&target)
                .ok_or_else(|| Error::Tool("UndertaleModCli output is missing".into()))?;
            let inspected = inspect_regular_file(output, MAX_STAGED_ARTIFACT_BYTES)
                .map_err(|error| Error::Tool(error.to_string()))?;
            account_output_size(&mut remaining_output_bytes, inspected.size())?;
            copy_absolute_exclusive_verified(output, &patch.target, Some(inspected.sha256()))?;
            completed += 1;
            emit(progress_event(
                operation_id,
                "patching",
                completed,
                plan.operation_count,
                Some(target),
                None,
            ));
        }
        Ok(full_log)
    }
}
