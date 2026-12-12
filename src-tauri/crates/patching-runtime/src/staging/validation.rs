use super::*;

pub(crate) fn revalidate_plan(runtime: &Runtime, plan: &PatchPlan) -> Result<(), StagingError> {
    validate_patch_plan(&PatchPlanRequest {
        game_root: plan.game_root.clone(),
        platform: runtime.platform,
        patches: plan
            .patches
            .iter()
            .map(|patch| patch.candidate.clone())
            .collect(),
    })
    .map(|_| ())
    .map_err(|_| {
        StagingError::new(
            StagingErrorCode::InvalidRequest,
            Some(PatchMechanism::Internal),
        )
    })
}

pub(crate) fn invalid_request() -> StagingError {
    StagingError::new(
        StagingErrorCode::InvalidRequest,
        Some(PatchMechanism::Internal),
    )
}

pub(crate) fn runtime_error(error: Error) -> StagingError {
    StagingError::from_runtime(error)
}

/// Checks that every selected patch can be staged on this machine without
/// reading any patch body: G3MTool must be packaged and each merge target must
/// have a base file. UndertaleModCli scripts stay unsupported.
pub(crate) fn validate_mechanisms(
    runtime: &Runtime,
    candidates: &[PatchCandidate],
) -> Result<(), StagingError> {
    for candidate in candidates {
        match candidate.patch_type {
            PatchType::Override | PatchType::Copy => {}
            PatchType::Xdelta | PatchType::G3mPatch => {
                g3m_tool(runtime)?;
                base_file(runtime, candidate)?;
            }
            PatchType::Csx => {
                return Err(StagingError::new(
                    StagingErrorCode::SandboxUnavailable,
                    Some(PatchMechanism::Csx),
                ));
            }
        }
    }
    Ok(())
}

pub(crate) const fn is_g3m(patch_type: PatchType) -> bool {
    matches!(patch_type, PatchType::Xdelta | PatchType::G3mPatch)
}

pub(crate) fn g3m_tool(runtime: &Runtime) -> Result<ToolPath, StagingError> {
    runtime.tool(ToolKind::G3mTool).map_err(|_| {
        StagingError::new(StagingErrorCode::ToolUnavailable, Some(PatchMechanism::G3m))
    })
}

/// The unmodified file a merge target's patches were made against.
pub(crate) struct BaseFile {
    pub(crate) root: PathBuf,
    pub(crate) relative: PathBuf,
    pub(crate) source: BaseSource,
}

/// Where a merge target's base file was resolved from.
pub(crate) enum BaseSource {
    /// The mapped file under the game root (target name unchanged).
    Native,
    /// The stored reference copy of the original platform's layout.
    Reference,
    /// The mapped platform file standing in for a renamed target
    /// (`game.ios` for `data.win`). Only `.g3mpatch` may use this: it
    /// is a resource-level patch that G3MTool applies to any platform
    /// build, so the declared `neededFiles` checksum (authored for the
    /// original layout's bytes) is unverifiable on this base.
    NativeFallback,
}

/// Mods name targets in the primary platform's layout (`chapter3_windows/data.win`).
/// When the platform mapping renames the data file (Mac `game.ios`), the bytes
/// differ. `.xdelta` is a byte diff and needs the stored Windows reference copy;
/// `.g3mpatch` is a resource-level patch and applies to the platform's own
/// data file when no reference copy is stored.
pub(crate) fn base_file(
    runtime: &Runtime,
    candidate: &PatchCandidate,
) -> Result<BaseFile, StagingError> {
    let invalid = || StagingError::new(StagingErrorCode::InvalidRequest, Some(PatchMechanism::G3m));
    let original = candidate.to.replace('\\', "/");
    let original = original.trim_start_matches("./");
    let original_relative = checked_relative(original).map_err(|_| invalid())?;
    let mapped_relative = checked_relative(&candidate.mapped_target).map_err(|_| invalid())?;
    let renamed = target_requires_reference(&original_relative, &mapped_relative);
    if !renamed {
        return Ok(BaseFile {
            root: runtime.game_root.clone(),
            relative: mapped_relative,
            source: BaseSource::Native,
        });
    }
    if let Some(root) = runtime.reference_root.clone() {
        if matches!(
            fs::symlink_metadata(root.join(&original_relative)),
            Ok(metadata) if metadata.is_file()
        ) {
            // Patches were authored against the original layout, and a
            // declared checksum verifies this exact base.
            return Ok(BaseFile {
                root,
                relative: original_relative,
                source: BaseSource::Reference,
            });
        }
    }
    if candidate.patch_type == PatchType::G3mPatch
        && matches!(
            fs::symlink_metadata(runtime.game_root.join(&mapped_relative)),
            Ok(metadata) if metadata.is_file()
        )
    {
        return Ok(BaseFile {
            root: runtime.game_root.clone(),
            relative: mapped_relative,
            source: BaseSource::NativeFallback,
        });
    }
    Err(StagingError::for_target(
        StagingErrorCode::ReferenceUnavailable,
        PatchMechanism::G3m,
        original,
    ))
}

pub(crate) fn target_requires_reference(original: &Path, mapped: &Path) -> bool {
    !original
        .file_name()
        .zip(mapped.file_name())
        .is_some_and(|(from, to)| {
            from.to_string_lossy().to_lowercase() == to.to_string_lossy().to_lowercase()
        })
}

pub(crate) fn target_key(target: &str, platform: PatchPlatform) -> String {
    let normalized = target.replace('\\', "/");
    if platform == PatchPlatform::Win32 {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

pub(crate) fn check_cancel(cancelled: &impl Fn() -> bool) -> Result<(), StagingError> {
    if cancelled() {
        Err(StagingError::new(StagingErrorCode::Cancelled, None))
    } else {
        Ok(())
    }
}
