use super::*;

pub(super) fn operation_paths(
    workspace: &Path,
    index: usize,
) -> Result<(PathBuf, PathBuf), StagingError> {
    let operation = workspace.join(format!("operation-{index:05}"));
    let output_directory = operation.join("output");
    fs::create_dir(&operation).map_err(StagingError::io)?;
    fs::create_dir(&output_directory).map_err(StagingError::io)?;
    inspect_directory_identity(&operation)
        .map_err(|error| StagingError::from_secure(error, StagingErrorCode::WorkspaceChanged))?;
    inspect_directory_identity(&output_directory)
        .map_err(|error| StagingError::from_secure(error, StagingErrorCode::WorkspaceChanged))?;
    let output = output_directory.join("artifact");
    Ok((output_directory, output))
}

pub(super) fn verify_workspace_path(
    workspace: &Path,
    output_directory: &Path,
    expected: &Path,
) -> Result<(), StagingError> {
    let relative = expected.strip_prefix(workspace).map_err(|_| {
        StagingError::new(
            StagingErrorCode::WorkspaceChanged,
            Some(PatchMechanism::Internal),
        )
    })?;
    if relative
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(StagingError::new(
            StagingErrorCode::WorkspaceChanged,
            Some(PatchMechanism::Internal),
        ));
    }
    let mut current = workspace.to_path_buf();
    for component in relative.parent().unwrap_or(Path::new("")).components() {
        current.push(component.as_os_str());
        inspect_directory_identity(&current).map_err(|error| {
            StagingError::from_secure(error, StagingErrorCode::WorkspaceChanged)
        })?;
    }
    if current != output_directory {
        return Err(StagingError::new(
            StagingErrorCode::WorkspaceChanged,
            Some(PatchMechanism::Internal),
        ));
    }
    let entries = fs::read_dir(output_directory)
        .map_err(StagingError::io)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StagingError::io)?;
    if entries.len() != 1 || entries[0].path() != expected {
        return Err(StagingError::new(
            StagingErrorCode::InvalidOutput,
            Some(PatchMechanism::Internal),
        ));
    }
    Ok(())
}
