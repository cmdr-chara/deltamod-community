use super::*;

pub(super) fn capture_target_precondition(
    game_root: &Path,
    target: &str,
) -> Result<TargetPrecondition, StagingError> {
    let relative = checked_relative(target).map_err(|_| {
        StagingError::new(
            StagingErrorCode::InvalidRequest,
            Some(PatchMechanism::Internal),
        )
    })?;
    let path = game_root.join(&relative);
    let mut ancestors = Vec::new();
    let mut current = game_root.to_path_buf();
    let parent = relative.parent().unwrap_or(Path::new(""));
    let mut first_missing_ancestor = None;
    for component in parent.components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(StagingError::new(
                StagingErrorCode::InvalidRequest,
                Some(PatchMechanism::Internal),
            ));
        }
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(_) => {
                let identity = inspect_directory_identity(&current).map_err(|error| {
                    StagingError::from_secure(error, StagingErrorCode::TargetChanged)
                })?;
                ancestors.push(DirectoryPrecondition {
                    path: current.clone(),
                    identity,
                });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                first_missing_ancestor = Some(current.clone());
                break;
            }
            Err(error) => return Err(StagingError::io(error)),
        }
    }
    let expected = if first_missing_ancestor.is_some() {
        ExpectedTarget::Absent
    } else {
        match fs::symlink_metadata(&path) {
            Ok(_) => ExpectedTarget::Present(
                inspect_regular_file(&path, MAX_STAGED_ARTIFACT_BYTES).map_err(|error| {
                    StagingError::from_secure(error, StagingErrorCode::TargetChanged)
                })?,
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => ExpectedTarget::Absent,
            Err(error) => return Err(StagingError::io(error)),
        }
    };
    Ok(TargetPrecondition {
        path,
        ancestors,
        first_missing_ancestor,
        expected,
    })
}

pub(super) fn verify_target_precondition(
    game_root: &Path,
    target: &PatchTargetIdentity,
    precondition: &TargetPrecondition,
) -> Result<(), StagingError> {
    let relative = checked_relative(&target.relative_path).map_err(|_| target_changed())?;
    if game_root.join(relative) != precondition.path
        || !is_confined_descendant(game_root, &precondition.path)
        || precondition
            .ancestors
            .iter()
            .any(|ancestor| !is_confined_descendant(game_root, &ancestor.path))
        || precondition
            .first_missing_ancestor
            .as_deref()
            .is_some_and(|missing| !is_confined_descendant(game_root, missing))
    {
        return Err(target_changed());
    }
    for ancestor in &precondition.ancestors {
        let current = inspect_directory_identity(&ancestor.path)
            .map_err(|error| StagingError::from_secure(error, StagingErrorCode::TargetChanged))?;
        if current != ancestor.identity {
            return Err(target_changed());
        }
    }
    if let Some(missing) = &precondition.first_missing_ancestor {
        return match fs::symlink_metadata(missing) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            _ => Err(target_changed()),
        };
    }
    match &precondition.expected {
        ExpectedTarget::Absent => match fs::symlink_metadata(&precondition.path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            _ => Err(target_changed()),
        },
        ExpectedTarget::Present(expected) => {
            let current = inspect_regular_file(&precondition.path, MAX_STAGED_ARTIFACT_BYTES)
                .map_err(|error| {
                    StagingError::from_secure(error, StagingErrorCode::TargetChanged)
                })?;
            if &current == expected {
                Ok(())
            } else {
                Err(target_changed())
            }
        }
    }
}

fn is_confined_descendant(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|relative| {
        !relative.as_os_str().is_empty()
            && relative
                .components()
                .all(|component| matches!(component, Component::Normal(_)))
    })
}

fn target_changed() -> StagingError {
    StagingError::new(
        StagingErrorCode::TargetChanged,
        Some(PatchMechanism::Internal),
    )
}
