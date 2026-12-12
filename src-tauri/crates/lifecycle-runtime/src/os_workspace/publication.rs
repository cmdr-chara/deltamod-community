use super::*;

#[cfg(windows)]
pub(super) fn publish_from_observation(
    source: &OsObservation,
    destination: &OsObservation,
    replace: bool,
    expected_sha256: &str,
) -> Result<(), FilesystemBoundaryError> {
    let relative = Path::new(destination.snapshot.path.as_str());
    let parent_relative = relative.parent().unwrap_or(Path::new(""));
    let name = relative
        .file_name()
        .ok_or(FilesystemBoundaryError::UnsafeAlias)?;
    let root = fence_windows::MutationRoot::open(&destination.root)
        .map_err(|_| FilesystemBoundaryError::UnsafeAlias)?;
    let mut parent = root.into_directory();
    for component in parent_relative.components() {
        let Component::Normal(component) = component else {
            return Err(FilesystemBoundaryError::UnsafeAlias);
        };
        parent = parent
            .open_mutation_directory(component)
            .map_err(|_| FilesystemBoundaryError::UnsafeAlias)?;
    }
    let temp_name = format!(
        ".deltamod-publish-{}-{}.tmp",
        std::process::id(),
        destination.snapshot.observation_sequence
    );
    let mut output = parent
        .create_new_file(OsStr::new(&temp_name))
        .map_err(|_| FilesystemBoundaryError::Io)?;
    let result = copy_relative_regular_file_to_open_file_verified(
        &source.root,
        Path::new(source.snapshot.path.as_str()),
        &mut output,
        MAX_FILE_BYTES,
    )
    .map_err(map_secure);
    drop(output);
    let (_size, sha256) = match result {
        Ok(value) => value,
        Err(error) => {
            let _ = parent.remove_child(OsStr::new(&temp_name));
            return Err(error);
        }
    };
    if !sha256.eq_ignore_ascii_case(expected_sha256) {
        let _ = parent.remove_child(OsStr::new(&temp_name));
        return Err(FilesystemBoundaryError::VerificationFailed);
    }
    let mutation = if replace {
        parent.replace_child(OsStr::new(&temp_name), name)
    } else {
        parent.rename_child_noreplace(OsStr::new(&temp_name), name)
    };
    mutation.map_err(|_| FilesystemBoundaryError::ObservationChanged)
}

#[cfg(unix)]
pub(super) fn publish_from_observation(
    source: &OsObservation,
    destination: &OsObservation,
    replace: bool,
    expected_sha256: &str,
) -> Result<(), FilesystemBoundaryError> {
    let source_relative = Path::new(source.snapshot.path.as_str());
    let destination_relative = Path::new(destination.snapshot.path.as_str());
    validate_relative_components(source_relative)?;
    validate_relative_components(destination_relative)?;
    let destination_parent = destination
        .root
        .join(destination_relative.parent().unwrap_or(Path::new("")));
    let parent_pin = destination
        .parent_pin
        .as_ref()
        .ok_or(FilesystemBoundaryError::UnsafeAlias)?;
    ensure_observation_path_current(source)?;
    ensure_observation_path_current(destination)?;
    parent_pin.verify(&destination_parent)?;

    let temp_name = format!(
        ".deltamod-publish-{}-{}.tmp",
        std::process::id(),
        destination.snapshot.observation_sequence
    );
    let destination_path = destination.root.join(destination_relative);
    let descriptor = rustix::fs::openat(
        &parent_pin.opened,
        temp_name.as_str(),
        rustix::fs::OFlags::RDWR
            | rustix::fs::OFlags::CREATE
            | rustix::fs::OFlags::EXCL
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
    )
    .map_err(|_| FilesystemBoundaryError::ObservationChanged)?;
    let mut output = fs::File::from(descriptor);
    let temp_identity =
        inspect_opened(&output, StoreObjectKind::RegularFile).map_err(map_identity)?;
    if let Err(error) = parent_pin.verify(&destination_parent) {
        drop(output);
        remove_owned_temp(parent_pin, &temp_name, &temp_identity);
        return Err(error);
    }

    let copied = copy_relative_regular_file_to_open_file_verified(
        &source.root,
        source_relative,
        &mut output,
        MAX_FILE_BYTES,
    )
    .map_err(map_secure);
    let (_size, sha256) = match copied {
        Ok(value) => value,
        Err(error) => {
            drop(output);
            remove_owned_temp(parent_pin, &temp_name, &temp_identity);
            return Err(error);
        }
    };
    if !sha256.eq_ignore_ascii_case(expected_sha256) {
        drop(output);
        remove_owned_temp(parent_pin, &temp_name, &temp_identity);
        return Err(FilesystemBoundaryError::VerificationFailed);
    }
    output.sync_all().map_err(|_| FilesystemBoundaryError::Io)?;
    if inspect_opened(&output, StoreObjectKind::RegularFile).map_err(map_identity)? != temp_identity
    {
        drop(output);
        remove_owned_temp(parent_pin, &temp_name, &temp_identity);
        return Err(FilesystemBoundaryError::ObservationChanged);
    }

    // Copying may be long-running. Reassert the exact destination snapshot and
    // parent identity immediately before the externally visible mutation.
    ensure_observation_path_current(destination)?;
    parent_pin.verify(&destination_parent)?;
    let name = destination_relative
        .file_name()
        .ok_or(FilesystemBoundaryError::UnsafeAlias)?;
    let mutation = if replace {
        rustix::fs::renameat(
            &parent_pin.opened,
            temp_name.as_str(),
            &parent_pin.opened,
            name,
        )
    } else {
        rustix::fs::renameat_with(
            &parent_pin.opened,
            temp_name.as_str(),
            &parent_pin.opened,
            name,
            rustix::fs::RenameFlags::NOREPLACE,
        )
    };
    if mutation.is_err() {
        drop(output);
        remove_owned_temp(parent_pin, &temp_name, &temp_identity);
        return Err(FilesystemBoundaryError::ObservationChanged);
    }
    let published_identity =
        inspect_opened(&output, StoreObjectKind::RegularFile).map_err(map_identity)?;
    if published_identity != temp_identity {
        return Err(FilesystemBoundaryError::ObservationChanged);
    }
    let published = inspect_regular_file(&destination_path, MAX_FILE_BYTES).map_err(map_secure)?;
    if !published.sha256().eq_ignore_ascii_case(expected_sha256) {
        return Err(FilesystemBoundaryError::VerificationFailed);
    }
    parent_pin
        .opened
        .sync_all()
        .map_err(|_| FilesystemBoundaryError::Io)
}

#[cfg(windows)]
pub(super) fn remove_observation(
    destination: &OsObservation,
) -> Result<(), FilesystemBoundaryError> {
    let relative = Path::new(destination.snapshot.path.as_str());
    let name = relative
        .file_name()
        .ok_or(FilesystemBoundaryError::UnsafeAlias)?;
    let root = fence_windows::MutationRoot::open(&destination.root)
        .map_err(|_| FilesystemBoundaryError::UnsafeAlias)?;
    let mut parent = root.into_directory();
    for component in relative.parent().unwrap_or(Path::new("")).components() {
        let Component::Normal(component) = component else {
            return Err(FilesystemBoundaryError::UnsafeAlias);
        };
        parent = parent
            .open_mutation_directory(component)
            .map_err(|_| FilesystemBoundaryError::UnsafeAlias)?;
    }
    parent
        .remove_child(name)
        .map_err(|_| FilesystemBoundaryError::ObservationChanged)
}

#[cfg(unix)]
pub(super) fn remove_observation(
    destination: &OsObservation,
) -> Result<(), FilesystemBoundaryError> {
    let relative = Path::new(destination.snapshot.path.as_str());
    validate_relative_components(relative)?;
    let parent_path = destination
        .root
        .join(relative.parent().unwrap_or(Path::new("")));
    let parent_pin = destination
        .parent_pin
        .as_ref()
        .ok_or(FilesystemBoundaryError::UnsafeAlias)?;
    ensure_observation_path_current(destination)?;
    parent_pin.verify(&parent_path)?;
    let name = relative
        .file_name()
        .ok_or(FilesystemBoundaryError::UnsafeAlias)?;
    rustix::fs::unlinkat(&parent_pin.opened, name, rustix::fs::AtFlags::empty())
        .map_err(|_| FilesystemBoundaryError::ObservationChanged)?;
    parent_pin
        .opened
        .sync_all()
        .map_err(|_| FilesystemBoundaryError::Io)
}
