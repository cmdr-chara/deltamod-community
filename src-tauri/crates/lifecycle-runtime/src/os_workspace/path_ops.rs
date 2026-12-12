use super::*;

pub(super) fn root_identity(path: &Path) -> Result<RootIdentity, FilesystemBoundaryError> {
    let canonical = canonical_directory(path)?;
    let identity = inspect_path(&canonical, StoreObjectKind::Directory).map_err(map_identity)?;
    Ok(root_identity_from_object(&canonical, &identity))
}

pub(super) fn root_identity_from_object(
    canonical: &Path,
    identity: &crate::store_identity::StableObjectIdentity,
) -> RootIdentity {
    #[cfg(windows)]
    let canonical_bytes = canonical.to_string_lossy().to_lowercase().into_bytes();
    #[cfg(unix)]
    let canonical_bytes = {
        use std::os::unix::ffi::OsStrExt as _;

        canonical.as_os_str().as_bytes().to_vec()
    };
    RootIdentity {
        canonical_path_sha256: hex_digest(&canonical_bytes),
        volume_id: identity.volume_id.to_string(),
        file_id: identity.file_id.to_string(),
    }
}

#[cfg(unix)]
pub(super) fn pin_existing_parent(
    root: &Path,
    relative: &Path,
) -> Result<Option<UnixDirectoryPin>, FilesystemBoundaryError> {
    let mut current = UnixDirectoryPin::open(root)?;
    for component in relative.parent().unwrap_or(Path::new("")).components() {
        let Component::Normal(component) = component else {
            return Err(FilesystemBoundaryError::UnsafeAlias);
        };
        let descriptor = match rustix::fs::openat(
            &current.opened,
            component,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        ) {
            Ok(descriptor) => descriptor,
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(_) => return Err(FilesystemBoundaryError::UnsafeAlias),
        };
        let opened = fs::File::from(descriptor);
        let identity = inspect_opened(&opened, StoreObjectKind::Directory).map_err(map_identity)?;
        current = UnixDirectoryPin { opened, identity };
    }
    Ok(Some(current))
}

#[cfg(unix)]
pub(super) fn ensure_observation_path_current(
    observation: &OsObservation,
) -> Result<(), FilesystemBoundaryError> {
    let relative = Path::new(observation.snapshot.path.as_str());
    validate_relative_components(relative)?;
    verify_ancestors(&observation.root, relative)?;
    if let Some(parent_pin) = &observation.parent_pin {
        parent_pin.verify(
            &observation
                .root
                .join(relative.parent().unwrap_or(Path::new(""))),
        )?;
    }
    let parent = observation
        .parent_pin
        .as_ref()
        .ok_or(FilesystemBoundaryError::ObservationChanged)?;
    let name = relative
        .file_name()
        .ok_or(FilesystemBoundaryError::UnsafeAlias)?;
    let opened = rustix::fs::openat(
        &parent.opened,
        name,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    );
    match (&observation.snapshot.state, opened) {
        (ObservedFileState::Missing, Err(rustix::io::Errno::NOENT)) => Ok(()),
        (ObservedFileState::Regular { file_id, .. }, Ok(descriptor)) => {
            let file = fs::File::from(descriptor);
            let identity =
                inspect_opened(&file, StoreObjectKind::RegularFile).map_err(map_identity)?;
            if format!("{}-{}", identity.volume_id, identity.file_id) == *file_id {
                Ok(())
            } else {
                Err(FilesystemBoundaryError::ObservationChanged)
            }
        }
        _ => Err(FilesystemBoundaryError::ObservationChanged),
    }
}

#[cfg(unix)]
pub(super) fn remove_owned_temp(
    parent: &UnixDirectoryPin,
    name: &str,
    identity: &StableObjectIdentity,
) {
    let opened = rustix::fs::openat(
        &parent.opened,
        name,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    );
    if let Ok(descriptor) = opened {
        let file = fs::File::from(descriptor);
        if inspect_opened(&file, StoreObjectKind::RegularFile)
            .is_ok_and(|current| &current == identity)
        {
            let _ = rustix::fs::unlinkat(&parent.opened, name, rustix::fs::AtFlags::empty());
        }
    }
}

pub(super) fn verify_ancestors(
    root: &Path,
    relative: &Path,
) -> Result<(), FilesystemBoundaryError> {
    let mut current = root.to_owned();
    for component in relative.parent().unwrap_or(Path::new("")).components() {
        let Component::Normal(component) = component else {
            return Err(FilesystemBoundaryError::UnsafeAlias);
        };
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata)
                if metadata.is_dir()
                    && !metadata.file_type().is_symlink()
                    && !is_reparse(&metadata) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            _ => return Err(FilesystemBoundaryError::UnsafeAlias),
        }
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn create_safe_parents(
    root: &Path,
    relative: &Path,
) -> Result<(), FilesystemBoundaryError> {
    create_safe_parents_pinned(root, &root_identity(root)?, relative)
}

#[cfg(windows)]
pub(super) fn create_safe_parents_pinned(
    root: &Path,
    expected: &RootIdentity,
    relative: &Path,
) -> Result<(), FilesystemBoundaryError> {
    use std::os::windows::fs::OpenOptionsExt as _;

    validate_relative_components(relative)?;
    // Same directory capabilities required by fence-windows MutationRoot:
    // list/add file/add subdirectory/delete child/traverse/read attributes.
    const DIRECTORY_MUTATION_ACCESS: u32 = 0x0001 | 0x0002 | 0x0004 | 0x0040 | 0x0020 | 0x0080;
    const BACKUP_SEMANTICS_NO_FOLLOW: u32 = 0x0200_0000 | 0x0020_0000;
    let opened = fs::OpenOptions::new()
        .read(true)
        .access_mode(DIRECTORY_MUTATION_ACCESS)
        .custom_flags(BACKUP_SEMANTICS_NO_FOLLOW)
        .open(root)
        .map_err(|_| FilesystemBoundaryError::UnsafeAlias)?;
    let identity =
        crate::store_identity::verify_opened_path(root, &opened, StoreObjectKind::Directory)
            .map_err(map_identity)?;
    if root_identity_from_object(root, &identity) != *expected {
        return Err(FilesystemBoundaryError::RootIdentityChanged);
    }
    let mut current = fence_windows::DirectoryHandle::from_directory_file(opened)
        .map_err(|_| FilesystemBoundaryError::UnsafeAlias)?;
    for component in relative.parent().unwrap_or(Path::new("")).components() {
        let Component::Normal(component) = component else {
            return Err(FilesystemBoundaryError::UnsafeAlias);
        };
        let exists = current
            .entries()
            .map_err(|_| FilesystemBoundaryError::UnsafeAlias)?
            .iter()
            .any(|entry| entry.name == component);
        if !exists {
            current
                .create_new_directory(component)
                .map_err(|_| FilesystemBoundaryError::ObservationChanged)?;
        }
        current = current
            .open_mutation_directory(component)
            .map_err(|_| FilesystemBoundaryError::UnsafeAlias)?;
    }
    Ok(())
}

#[cfg(unix)]
pub(super) fn create_safe_parents(
    root: &Path,
    relative: &Path,
) -> Result<(), FilesystemBoundaryError> {
    create_safe_parents_from_pin(&UnixDirectoryPin::open(root)?, relative).map(|_| ())
}

#[cfg(unix)]
pub(super) fn create_safe_parents_from_pin(
    root: &UnixDirectoryPin,
    relative: &Path,
) -> Result<UnixDirectoryPin, FilesystemBoundaryError> {
    validate_relative_components(relative)?;
    let mut current = UnixDirectoryPin {
        opened: root
            .opened
            .try_clone()
            .map_err(|_| FilesystemBoundaryError::Io)?,
        identity: root.identity.clone(),
    };
    for component in relative.parent().unwrap_or(Path::new("")).components() {
        let Component::Normal(component) = component else {
            return Err(FilesystemBoundaryError::UnsafeAlias);
        };
        let flags = rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::DIRECTORY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::CLOEXEC;
        let descriptor = match rustix::fs::openat(
            &current.opened,
            component,
            flags,
            rustix::fs::Mode::empty(),
        ) {
            Ok(descriptor) => descriptor,
            Err(rustix::io::Errno::NOENT) => {
                rustix::fs::mkdirat(
                    &current.opened,
                    component,
                    rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR | rustix::fs::Mode::XUSR,
                )
                .or_else(|error| {
                    (error == rustix::io::Errno::EXIST)
                        .then_some(())
                        .ok_or(error)
                })
                .map_err(|_| FilesystemBoundaryError::UnsafeAlias)?;
                current
                    .opened
                    .sync_all()
                    .map_err(|_| FilesystemBoundaryError::Io)?;
                rustix::fs::openat(&current.opened, component, flags, rustix::fs::Mode::empty())
                    .map_err(|_| FilesystemBoundaryError::UnsafeAlias)?
            }
            Err(_) => return Err(FilesystemBoundaryError::UnsafeAlias),
        };
        let opened = fs::File::from(descriptor);
        let identity = inspect_opened(&opened, StoreObjectKind::Directory).map_err(map_identity)?;
        current = UnixDirectoryPin { opened, identity };
    }
    Ok(current)
}

pub(super) fn remove_generated_tree(root: &Path) -> Result<(), FilesystemBoundaryError> {
    let root_identity = inspect_path(root, StoreObjectKind::Directory).map_err(map_identity)?;
    for entry in fs::read_dir(root).map_err(|_| FilesystemBoundaryError::Io)? {
        let path = entry.map_err(|_| FilesystemBoundaryError::Io)?.path();
        let metadata = fs::symlink_metadata(&path).map_err(|_| FilesystemBoundaryError::Io)?;
        if metadata.file_type().is_symlink() || is_reparse(&metadata) {
            return Err(FilesystemBoundaryError::UnsafeAlias);
        }
        if metadata.is_dir() {
            inspect_path(&path, StoreObjectKind::Directory).map_err(map_identity)?;
            remove_generated_tree(&path)?;
        } else if metadata.is_file() {
            inspect_path(&path, StoreObjectKind::RegularFile).map_err(map_identity)?;
            fs::remove_file(&path).map_err(|_| FilesystemBoundaryError::Io)?;
        } else {
            return Err(FilesystemBoundaryError::UnsafeAlias);
        }
    }
    if inspect_path(root, StoreObjectKind::Directory).map_err(map_identity)? != root_identity {
        return Err(FilesystemBoundaryError::ObservationChanged);
    }
    fs::remove_dir(root).map_err(|_| FilesystemBoundaryError::Io)
}

#[cfg(unix)]
pub(super) fn sync_directory(path: &Path) -> Result<(), FilesystemBoundaryError> {
    fs::File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| FilesystemBoundaryError::Io)
}

#[cfg(windows)]
pub(super) fn sync_directory(path: &Path) -> Result<(), FilesystemBoundaryError> {
    use std::os::windows::fs::OpenOptionsExt as _;

    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    options
        .open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| FilesystemBoundaryError::Io)
}

pub(super) fn identity_key(path: &str) -> String {
    #[cfg(windows)]
    {
        path.replace('\\', "/").to_lowercase()
    }
    #[cfg(unix)]
    {
        path.to_owned()
    }
}

pub(super) fn valid_workspace_id(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

pub(super) fn validate_relative_components(relative: &Path) -> Result<(), FilesystemBoundaryError> {
    if relative.as_os_str().is_empty() || relative.is_absolute() {
        return Err(FilesystemBoundaryError::UnsafeAlias);
    }
    let mut saw_component = false;
    for component in relative.components() {
        match component {
            Component::Normal(name) if !name.is_empty() => saw_component = true,
            _ => return Err(FilesystemBoundaryError::UnsafeAlias),
        }
    }
    if saw_component {
        Ok(())
    } else {
        Err(FilesystemBoundaryError::UnsafeAlias)
    }
}
pub(super) fn hex_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
pub(super) fn map_secure(_: deltamod_tools_runtime::SecurePathError) -> FilesystemBoundaryError {
    FilesystemBoundaryError::UnsafeAlias
}
pub(super) fn map_identity(error: crate::store_identity::IdentityError) -> FilesystemBoundaryError {
    match error {
        crate::store_identity::IdentityError::Io(_) => FilesystemBoundaryError::Io,
        _ => FilesystemBoundaryError::UnsafeAlias,
    }
}
#[cfg(unix)]
pub(super) fn map_root_identity(error: IdentityError) -> FilesystemBoundaryError {
    match error {
        IdentityError::Replaced => FilesystemBoundaryError::RootIdentityChanged,
        IdentityError::Io(error) if error.kind() == io::ErrorKind::NotFound => {
            FilesystemBoundaryError::RootIdentityChanged
        }
        IdentityError::Io(_) => FilesystemBoundaryError::Io,
        _ => FilesystemBoundaryError::UnsafeAlias,
    }
}
pub(super) fn map_fence(error: MutationFenceError) -> FilesystemBoundaryError {
    match error {
        MutationFenceError::StaleJournalSequence | MutationFenceError::InvalidJournal => {
            FilesystemBoundaryError::StaleJournal
        }
        _ => FilesystemBoundaryError::LostLease,
    }
}

#[cfg(windows)]
pub(super) fn is_reparse(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    metadata.file_attributes() & 0x400 != 0
}

#[cfg(unix)]
pub(super) fn is_reparse(_metadata: &fs::Metadata) -> bool {
    false
}
