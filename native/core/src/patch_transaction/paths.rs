use super::*;

pub(super) fn normalized_relative(value: &str) -> Result<PathBuf, TransactionError> {
    if value.len() > MAX_STRING_BYTES {
        return Err(TransactionError::Invalid);
    }
    let path = crate::path_security::validate_relative_path(value)
        .map_err(|_| TransactionError::Invalid)?;
    if path == Path::new(".") {
        return Err(TransactionError::Invalid);
    }
    Ok(path)
}

pub(super) fn normalized_relative_name(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

pub(super) fn relative(root: &Path, value: &str) -> Result<PathBuf, TransactionError> {
    let result = root.join(normalized_relative(value)?);
    if !result.starts_with(root) {
        return Err(TransactionError::Invalid);
    }
    Ok(result)
}

pub(super) fn create_missing_parents(root: &Path, relative: &Path) -> Result<(), TransactionError> {
    let canonical_root = fs::canonicalize(root)?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Err(error) = fs::create_dir(&current) {
                    if error.kind() != io::ErrorKind::AlreadyExists {
                        return Err(TransactionError::Io(error));
                    }
                }
                fs::symlink_metadata(&current).map_err(TransactionError::Io)?
            }
            Err(error) => return Err(TransactionError::Io(error)),
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() || is_reparse_point(&metadata) {
            return Err(TransactionError::Invalid);
        }
        let canonical = fs::canonicalize(&current).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                TransactionError::Invalid
            } else {
                TransactionError::Io(error)
            }
        })?;
        if !canonical.starts_with(&canonical_root) {
            return Err(TransactionError::Invalid);
        }
    }
    Ok(())
}

pub(super) fn regular(path: &Path) -> Result<fs::Metadata, TransactionError> {
    let metadata = fs::symlink_metadata(path).map_err(TransactionError::Io)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(TransactionError::Invalid);
    }
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(&metadata) != 1 {
        return Err(TransactionError::Invalid);
    }
    Ok(metadata)
}

pub(super) fn safe_parent(path: &Path) -> Result<(), TransactionError> {
    let parent = path.parent().ok_or(TransactionError::Invalid)?;
    let metadata = fs::symlink_metadata(parent).map_err(TransactionError::Io)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(TransactionError::Invalid);
    }
    Ok(())
}

#[cfg(all(
    unix,
    any(target_os = "linux", target_os = "android", target_vendor = "apple")
))]
pub(super) fn linked_component_exists(
    root: &Path,
    relative_parent: &Path,
) -> Result<bool, TransactionError> {
    if fs::symlink_metadata(root)?.file_type().is_symlink() {
        return Ok(true);
    }
    let mut current = root.to_path_buf();
    for component in relative_parent.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => return Ok(true),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(TransactionError::Io(error)),
        }
    }
    Ok(false)
}

#[cfg(all(
    unix,
    any(target_os = "linux", target_os = "android", target_vendor = "apple")
))]
pub(super) fn rename_following_validated_internal_links(
    root: &Path,
    from: &Path,
    to: &Path,
) -> Result<(), TransactionError> {
    let canonical_root = fs::canonicalize(root)?;
    let source_path = root.join(from);
    let target_path = root.join(to);
    validate_existing_ancestors(&canonical_root, &source_path)?;
    validate_existing_ancestors(&canonical_root, &target_path)?;
    fs::rename(source_path, target_path).map_err(TransactionError::Io)
}

#[cfg(all(
    unix,
    any(target_os = "linux", target_os = "android", target_vendor = "apple")
))]
pub(super) fn open_relative_parent(
    root: &Path,
    relative: &Path,
) -> Result<(rustix::fd::OwnedFd, std::ffi::OsString), TransactionError> {
    use rustix::fs::{Mode, OFlags};

    let names: Vec<_> = relative
        .components()
        .map(|component| component.as_os_str().to_owned())
        .collect();
    if names.is_empty() {
        return Err(TransactionError::Invalid);
    }
    let mut directory = rustix::fs::open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| TransactionError::Io(io::Error::from_raw_os_error(error.raw_os_error())))?;
    for name in &names[..names.len() - 1] {
        directory = rustix::fs::openat(
            &directory,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| {
            TransactionError::Io(io::Error::from_raw_os_error(error.raw_os_error()))
        })?;
    }
    Ok((directory, names[names.len() - 1].clone()))
}

#[cfg(all(
    unix,
    any(target_os = "linux", target_os = "android", target_vendor = "apple")
))]
pub(super) fn rename_noreplace_within(
    root: &Path,
    from: &Path,
    to: &Path,
) -> Result<(), TransactionError> {
    let empty = Path::new("");
    let source_parent_relative = from.parent().unwrap_or(empty);
    let target_parent_relative = to.parent().unwrap_or(empty);
    // Internal links are part of the established journal contract. Use the
    // legacy following rename only for paths that visibly contain one, after
    // revalidating that their nearest ancestors remain inside the game root.
    if linked_component_exists(root, source_parent_relative)?
        || linked_component_exists(root, target_parent_relative)?
    {
        return rename_following_validated_internal_links(root, from, to);
    }

    let (source_parent, source_name) = open_relative_parent(root, from)?;
    let (target_parent, target_name) = open_relative_parent(root, to)?;
    rustix::fs::renameat_with(
        &source_parent,
        source_name,
        &target_parent,
        target_name,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(|error| TransactionError::Io(io::Error::from_raw_os_error(error.raw_os_error())))
}

#[cfg(windows)]
pub(super) fn rename_noreplace_within(
    root: &Path,
    from: &Path,
    to: &Path,
) -> Result<(), TransactionError> {
    // Pin both ancestor chains without delete sharing for the whole rename.
    // While the pins are held no pinned component can be renamed, deleted, or
    // replaced, so the parent paths handed to the handle-relative primitive
    // cannot be redirected. The leaf open, reparse rejection, and no-replace
    // destination enforcement are then atomic inside the primitive itself.
    let pin_error = |error: deltamod_tools_runtime::SecurePathError| {
        TransactionError::Io(io::Error::other(error.to_string()))
    };
    let source_pins =
        deltamod_tools_runtime::pin_mutation_ancestors(root, from).map_err(pin_error)?;
    let target_pins =
        deltamod_tools_runtime::pin_mutation_ancestors(root, to).map_err(pin_error)?;
    deltamod_windows_cross_rename::rename_across_directories_noreplace(
        source_pins.parent_path(),
        source_pins.leaf_name(),
        target_pins.parent_path(),
        target_pins.leaf_name(),
        None,
    )
    .map_err(|error| TransactionError::Io(io::Error::other(error.to_string())))
}

#[cfg(not(any(
    windows,
    all(
        unix,
        any(target_os = "linux", target_os = "android", target_vendor = "apple")
    )
)))]
pub(super) fn rename_noreplace_within(
    root: &Path,
    from: &Path,
    to: &Path,
) -> Result<(), TransactionError> {
    // Less common Unix targets keep the prior best-effort behavior: this
    // workspace does not yet have a portable cross-parent no-replace rename
    // there. Linux, Android, Apple, and Windows targets use strict
    // implementations above.
    fs::rename(root.join(from), root.join(to)).map_err(TransactionError::Io)
}

pub(super) fn rename_noreplace_in_root(
    root: &Path,
    from: &Path,
    to: &Path,
) -> Result<(), TransactionError> {
    let from_relative = from
        .strip_prefix(root)
        .map_err(|_| TransactionError::Invalid)?;
    let to_relative = to
        .strip_prefix(root)
        .map_err(|_| TransactionError::Invalid)?;
    rename_noreplace_within(root, from_relative, to_relative)
}

pub(super) fn rename_noreplace_same_parent(from: &Path, to: &Path) -> Result<(), TransactionError> {
    let parent = from.parent().ok_or(TransactionError::Invalid)?;
    if to.parent() != Some(parent) {
        return Err(TransactionError::Invalid);
    }
    let from_name = from.file_name().ok_or(TransactionError::Invalid)?;
    let to_name = to.file_name().ok_or(TransactionError::Invalid)?;
    rename_noreplace_within(parent, Path::new(from_name), Path::new(to_name))
}

pub(super) fn valid_transaction_id(value: &str) -> bool {
    let Some((timestamp, process)) = value.split_once('-') else {
        return false;
    };
    !timestamp.is_empty()
        && !process.is_empty()
        && timestamp.bytes().all(|byte| byte.is_ascii_digit())
        && process.bytes().all(|byte| byte.is_ascii_digit())
}

pub(super) fn nearest_existing_ancestor(path: &Path) -> Result<PathBuf, TransactionError> {
    let mut current = path;
    loop {
        match fs::symlink_metadata(current) {
            Ok(_) => return Ok(current.to_path_buf()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some(parent) = current.parent() else {
                    return Err(TransactionError::Invalid);
                };
                if parent == current {
                    return Err(TransactionError::Invalid);
                }
                current = parent;
            }
            Err(error) => return Err(TransactionError::Io(error)),
        }
    }
}

pub(super) fn validate_existing_ancestors(
    canonical_root: &Path,
    path: &Path,
) -> Result<(), TransactionError> {
    let ancestor = nearest_existing_ancestor(path)?;
    let canonical_ancestor = fs::canonicalize(ancestor).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            TransactionError::Invalid
        } else {
            TransactionError::Io(error)
        }
    })?;
    if !canonical_ancestor.starts_with(canonical_root) {
        return Err(TransactionError::Invalid);
    }
    Ok(())
}
