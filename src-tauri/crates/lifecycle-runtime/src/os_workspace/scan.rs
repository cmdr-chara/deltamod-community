use super::*;

pub(super) fn scan_workspaces(
    workspace_root: &Path,
    transaction_identity: &RootIdentity,
) -> Result<ScannedWorkspaces, FilesystemBoundaryError> {
    let mut active = HashMap::new();
    let mut recovery = HashMap::new();
    for entry in fs::read_dir(workspace_root).map_err(|_| FilesystemBoundaryError::Io)? {
        let path = entry.map_err(|_| FilesystemBoundaryError::Io)?.path();
        let metadata = fs::symlink_metadata(&path).map_err(|_| FilesystemBoundaryError::Io)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() || is_reparse(&metadata) {
            return Err(FilesystemBoundaryError::UnsafeAlias);
        }
        let workspace_name = path
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or(FilesystemBoundaryError::UnsafeAlias)?
            .to_owned();
        if workspace_name.starts_with(RECOVERY_QUARANTINE_PREFIX) {
            inspect_path(&path, StoreObjectKind::Directory).map_err(map_identity)?;
            continue;
        }
        let marker_path = path.join(WORKSPACE_MARKER);
        let marker_metadata = fs::symlink_metadata(&marker_path)
            .map_err(|_| FilesystemBoundaryError::VerificationFailed)?;
        if !marker_metadata.is_file()
            || marker_metadata.file_type().is_symlink()
            || is_reparse(&marker_metadata)
            || marker_metadata.len() > 16 * 1024
        {
            return Err(FilesystemBoundaryError::UnsafeAlias);
        }
        let marker_bytes =
            read_relative_regular_file(&path, Path::new(WORKSPACE_MARKER), 16 * 1024)
                .map_err(map_secure)?;
        let marker: WorkspaceMarker = serde_json::from_slice(&marker_bytes)
            .map_err(|_| FilesystemBoundaryError::VerificationFailed)?;
        if marker.schema_version != 1
            || !valid_workspace_id(&marker.operation_id, 128)
            || !valid_workspace_id(&marker.recovery_generation_id, 128)
            || active.contains_key(&marker.operation_id)
            || recovery.contains_key(&marker.recovery_generation_id)
        {
            return Err(FilesystemBoundaryError::VerificationFailed);
        }
        let staging = path.join("staging-root");
        let backup = path.join("backup-root");
        let operation_identity =
            inspect_path(&path, StoreObjectKind::Directory).map_err(map_identity)?;
        #[cfg(unix)]
        let operation_pin = UnixDirectoryPin::open(&path)?;
        #[cfg(unix)]
        let backup_pin = UnixDirectoryPin::open(&backup)?;
        #[cfg(unix)]
        let backup_identity = backup_pin.root_identity(&backup);
        #[cfg(windows)]
        let backup_identity = root_identity(&backup)?;
        recovery.insert(
            marker.recovery_generation_id,
            RecoveryBackup {
                operation_id: marker.operation_id.clone(),
                operation_root: path.clone(),
                operation_identity,
                workspace_name,
                path: backup.clone(),
                identity: backup_identity.clone(),
                #[cfg(unix)]
                pin: backup_pin,
            },
        );
        if staging.is_dir() {
            #[cfg(unix)]
            let staging_pin = UnixDirectoryPin::open(&staging)?;
            #[cfg(unix)]
            let staging_identity = staging_pin.root_identity(&staging);
            #[cfg(windows)]
            let staging_identity = root_identity(&staging)?;
            let roots = WorkspaceRoots {
                transaction: transaction_identity.clone(),
                staging: staging_identity,
                backup: backup_identity,
            };
            active.insert(
                marker.operation_id,
                ActiveWorkspace {
                    operation_root: path,
                    staging,
                    backup,
                    roots,
                    #[cfg(unix)]
                    operation_pin,
                    #[cfg(unix)]
                    staging_pin,
                },
            );
        }
    }
    Ok((active, recovery))
}

pub(super) fn write_workspace_marker(
    operation_root: &Path,
    marker: &WorkspaceMarker,
) -> Result<(), FilesystemBoundaryError> {
    use std::io::Write as _;
    let path = operation_root.join(WORKSPACE_MARKER);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|_| FilesystemBoundaryError::Io)?;
    let bytes =
        serde_json::to_vec(marker).map_err(|_| FilesystemBoundaryError::VerificationFailed)?;
    file.write_all(&bytes)
        .map_err(|_| FilesystemBoundaryError::Io)?;
    file.flush().map_err(|_| FilesystemBoundaryError::Io)?;
    file.sync_all().map_err(|_| FilesystemBoundaryError::Io)
}

pub(super) fn read_workspace_marker(
    path: &Path,
) -> Result<WorkspaceMarker, FilesystemBoundaryError> {
    let metadata = fs::symlink_metadata(path).map_err(|_| FilesystemBoundaryError::Io)?;
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || is_reparse(&metadata)
        || metadata.len() > 16 * 1024
    {
        return Err(FilesystemBoundaryError::UnsafeAlias);
    }
    let parent = path.parent().ok_or(FilesystemBoundaryError::Io)?;
    let name = path.file_name().ok_or(FilesystemBoundaryError::Io)?;
    let bytes =
        read_relative_regular_file(parent, Path::new(name), 16 * 1024).map_err(map_secure)?;
    serde_json::from_slice(&bytes).map_err(|_| FilesystemBoundaryError::VerificationFailed)
}

pub(super) fn verify_workspace_marker(
    operation_root: &Path,
    operation_id: &str,
    generation_id: &str,
) -> Result<(), FilesystemBoundaryError> {
    let marker = read_workspace_marker(&operation_root.join(WORKSPACE_MARKER))?;
    if marker.schema_version == 1
        && marker.operation_id == operation_id
        && marker.recovery_generation_id == generation_id
    {
        Ok(())
    } else {
        Err(FilesystemBoundaryError::VerificationFailed)
    }
}

pub(super) fn inspect_optional_directory(
    path: &Path,
) -> Result<Option<crate::store_identity::StableObjectIdentity>, FilesystemBoundaryError> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(FilesystemBoundaryError::Io),
        Ok(metadata)
            if !metadata.is_dir() || metadata.file_type().is_symlink() || is_reparse(&metadata) =>
        {
            Err(FilesystemBoundaryError::UnsafeAlias)
        }
        Ok(_) => inspect_path(path, StoreObjectKind::Directory)
            .map(Some)
            .map_err(map_identity),
    }
}

pub(super) fn measure_generated_tree(root: &Path) -> Result<u64, FilesystemBoundaryError> {
    let expected_root = inspect_path(root, StoreObjectKind::Directory).map_err(map_identity)?;
    let size = measure_generated_tree_inner(root)?;
    if inspect_path(root, StoreObjectKind::Directory).map_err(map_identity)? != expected_root {
        return Err(FilesystemBoundaryError::ObservationChanged);
    }
    Ok(size)
}

fn measure_generated_tree_inner(root: &Path) -> Result<u64, FilesystemBoundaryError> {
    let mut total = 0_u64;
    for entry in fs::read_dir(root).map_err(|_| FilesystemBoundaryError::Io)? {
        let path = entry.map_err(|_| FilesystemBoundaryError::Io)?.path();
        let metadata = fs::symlink_metadata(&path).map_err(|_| FilesystemBoundaryError::Io)?;
        if metadata.file_type().is_symlink() || is_reparse(&metadata) {
            return Err(FilesystemBoundaryError::UnsafeAlias);
        }
        let size = if metadata.is_dir() {
            inspect_path(&path, StoreObjectKind::Directory).map_err(map_identity)?;
            measure_generated_tree_inner(&path)?
        } else if metadata.is_file() {
            inspect_path(&path, StoreObjectKind::RegularFile).map_err(map_identity)?;
            metadata.len()
        } else {
            return Err(FilesystemBoundaryError::UnsafeAlias);
        };
        total = total
            .checked_add(size)
            .ok_or(FilesystemBoundaryError::VerificationFailed)?;
    }
    Ok(total)
}

pub(super) fn purge_workspace_to_marker(root: &Path) -> Result<(), FilesystemBoundaryError> {
    for entry in fs::read_dir(root).map_err(|_| FilesystemBoundaryError::Io)? {
        let path = entry.map_err(|_| FilesystemBoundaryError::Io)?.path();
        if path.file_name() == Some(OsStr::new(WORKSPACE_MARKER)) {
            continue;
        }
        let metadata = fs::symlink_metadata(&path).map_err(|_| FilesystemBoundaryError::Io)?;
        if metadata.file_type().is_symlink() || is_reparse(&metadata) {
            return Err(FilesystemBoundaryError::UnsafeAlias);
        }
        if metadata.is_dir() {
            remove_generated_tree(&path)?;
        } else if metadata.is_file() {
            inspect_path(&path, StoreObjectKind::RegularFile).map_err(map_identity)?;
            fs::remove_file(&path).map_err(|_| FilesystemBoundaryError::Io)?;
        } else {
            return Err(FilesystemBoundaryError::UnsafeAlias);
        }
    }
    sync_directory(root)
}

pub(super) fn ensure_marker_shell(
    root: &Path,
    operation_id: &str,
    generation_id: &str,
) -> Result<(), FilesystemBoundaryError> {
    verify_workspace_marker(root, operation_id, generation_id)?;
    let mut entries = fs::read_dir(root).map_err(|_| FilesystemBoundaryError::Io)?;
    let first = entries
        .next()
        .transpose()
        .map_err(|_| FilesystemBoundaryError::Io)?
        .ok_or(FilesystemBoundaryError::VerificationFailed)?;
    if first.file_name() != OsStr::new(WORKSPACE_MARKER)
        || entries
            .next()
            .transpose()
            .map_err(|_| FilesystemBoundaryError::Io)?
            .is_some()
    {
        return Err(FilesystemBoundaryError::VerificationFailed);
    }
    Ok(())
}

pub(super) fn same_persisted_root(expected: &RootIdentity, current: &RootIdentity) -> bool {
    expected == current
        || (expected
            .volume_id
            .parse::<u128>()
            .is_ok_and(is_legacy_mac_volume_id)
            && expected.canonical_path_sha256 == current.canonical_path_sha256
            && expected.file_id == current.file_id)
}
