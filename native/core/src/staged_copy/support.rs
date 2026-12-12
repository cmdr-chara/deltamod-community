use super::{EntryKind, Identity, Snapshot, StagedCopyError};
use crate::path_security::validate_relative_path;
use std::fs::{self, File};
use std::io;
use std::path::Path;

#[cfg(windows)]
pub(super) fn map_windows_source_error(error: fence_windows::WindowsError) -> StagedCopyError {
    StagedCopyError::SourceUnreadable(io::Error::other(error.to_string()))
}

pub(super) fn validate_name(name: &str) -> Result<(), StagedCopyError> {
    let normalized = validate_relative_path(name).map_err(|_| StagedCopyError::SourceUnsafeName)?;
    if normalized.components().count() != 1 || normalized.as_os_str() != name {
        return Err(StagedCopyError::SourceUnsafeName);
    }
    Ok(())
}

pub(super) fn ensure_missing(path: &Path, error: StagedCopyError) -> Result<(), StagedCopyError> {
    match fs::symlink_metadata(path) {
        Err(io_error) if io_error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(io_error) => Err(StagedCopyError::CopyFailed(io_error)),
        Ok(_) => Err(error),
    }
}

pub(super) fn metadata_without_links(path: &Path) -> Result<fs::Metadata, StagedCopyError> {
    let metadata = fs::symlink_metadata(path).map_err(StagedCopyError::SourceUnreadable)?;
    if metadata.file_type().is_symlink() || is_reparse_point(&metadata) {
        return Err(StagedCopyError::SourceLinkBlocked);
    }
    Ok(metadata)
}

pub(super) fn verify_snapshot(path: &Path, expected: &Snapshot) -> Result<(), StagedCopyError> {
    let metadata = metadata_without_links(path).map_err(|_| StagedCopyError::SourceChanged)?;
    let actual = snapshot(path, &metadata, expected.kind.clone())
        .map_err(|_| StagedCopyError::SourceChanged)?;
    if actual == *expected {
        Ok(())
    } else {
        Err(StagedCopyError::SourceChanged)
    }
}

pub(super) fn verify_directory_identity(
    path: &Path,
    expected: &Snapshot,
) -> Result<(), StagedCopyError> {
    let metadata = metadata_without_links(path).map_err(|_| StagedCopyError::SourceChanged)?;
    if metadata.is_dir() && identity(path, &metadata)? == expected.identity {
        Ok(())
    } else {
        Err(StagedCopyError::SourceChanged)
    }
}

#[cfg(not(windows))]
pub(super) fn snapshot(
    path: &Path,
    metadata: &fs::Metadata,
    kind: EntryKind,
) -> Result<Snapshot, StagedCopyError> {
    Ok(Snapshot {
        identity: identity(path, metadata)?,
        len: metadata.len(),
        modified: metadata.modified().ok(),
        kind,
        links: link_count(path, metadata)?,
        #[cfg(unix)]
        mode: {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode()
        },
    })
}

#[cfg(windows)]
pub(super) fn snapshot(
    path: &Path,
    metadata: &fs::Metadata,
    kind: EntryKind,
) -> Result<Snapshot, StagedCopyError> {
    let native = windows_node_metadata(path)?;
    Ok(snapshot_with_native(
        metadata,
        kind,
        native.identity,
        native.link_count,
        native.size,
    ))
}

#[cfg(windows)]
pub(super) fn snapshot_with_native(
    metadata: &fs::Metadata,
    kind: EntryKind,
    identity: Identity,
    link_count: u32,
    size: u64,
) -> Snapshot {
    Snapshot {
        identity,
        len: size,
        modified: metadata.modified().ok(),
        kind,
        links: u64::from(link_count),
    }
}

#[cfg(unix)]
pub(super) fn identity(_path: &Path, metadata: &fs::Metadata) -> Result<Identity, StagedCopyError> {
    use std::os::unix::fs::MetadataExt;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
pub(super) fn identity(path: &Path, _metadata: &fs::Metadata) -> Result<Identity, StagedCopyError> {
    Ok(windows_node_metadata(path)?.identity)
}

#[cfg(windows)]
pub(super) fn windows_node_metadata(
    path: &Path,
) -> Result<fence_windows::NodeMetadata, StagedCopyError> {
    use fence_windows::RootHandle;
    let parent = path.parent().ok_or(StagedCopyError::SourceChanged)?;
    let name = path.file_name().ok_or(StagedCopyError::SourceChanged)?;
    let root = RootHandle::open(parent)
        .map_err(|error| StagedCopyError::SourceUnreadable(io::Error::other(error.to_string())))?;
    let node = root
        .directory()
        .open_named_child(name)
        .map_err(|error| StagedCopyError::SourceUnreadable(io::Error::other(error.to_string())))?;
    Ok(node.metadata())
}

#[cfg(not(any(unix, windows)))]
pub(super) fn identity(
    _path: &Path,
    _metadata: &fs::Metadata,
) -> Result<Identity, StagedCopyError> {
    Ok(())
}

#[cfg(unix)]
pub(super) fn link_count(_path: &Path, metadata: &fs::Metadata) -> Result<u64, StagedCopyError> {
    use std::os::unix::fs::MetadataExt;
    Ok(metadata.nlink())
}

#[cfg(not(any(unix, windows)))]
pub(super) fn link_count(_path: &Path, _metadata: &fs::Metadata) -> Result<u64, StagedCopyError> {
    Ok(1)
}

#[cfg(windows)]
pub(super) fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_attributes() & 0x400 != 0
}

#[cfg(not(windows))]
pub(super) fn is_reparse_point(_metadata: &fs::Metadata) -> bool {
    false
}

pub(super) fn sync_directory(path: &Path) -> Result<(), StagedCopyError> {
    match File::open(path).and_then(|directory| directory.sync_all()) {
        Ok(()) => Ok(()),
        Err(error) if cfg!(windows) && error.kind() == io::ErrorKind::PermissionDenied => Ok(()),
        Err(error) => Err(StagedCopyError::CopyFailed(error)),
    }
}

pub(super) fn map_staging_create(error: io::Error) -> StagedCopyError {
    if error.kind() == io::ErrorKind::AlreadyExists {
        StagedCopyError::StagingCollision
    } else {
        StagedCopyError::CopyFailed(error)
    }
}

#[cfg(windows)]
pub(super) fn atomic_rename_noreplace(
    _parent: &Path,
    staging: &Path,
    destination: &Path,
    commit_parent: &fence_windows::MutationRoot,
) -> Result<(), StagedCopyError> {
    let source = staging
        .file_name()
        .ok_or(StagedCopyError::NonAtomicCommit)?;
    let target = destination
        .file_name()
        .ok_or(StagedCopyError::NonAtomicCommit)?;
    commit_parent
        .directory()
        .rename_child_noreplace(source, target)
        .map_err(|error| {
            if fs::symlink_metadata(destination).is_ok() {
                StagedCopyError::DestinationExists
            } else {
                StagedCopyError::CopyFailed(io::Error::other(error.to_string()))
            }
        })
}

#[cfg(unix)]
pub(super) fn atomic_rename_noreplace(
    _parent: &Path,
    staging: &Path,
    destination: &Path,
    commit_parent: &std::os::fd::OwnedFd,
) -> Result<(), StagedCopyError> {
    let source = staging
        .file_name()
        .ok_or(StagedCopyError::NonAtomicCommit)?;
    let target = destination
        .file_name()
        .ok_or(StagedCopyError::NonAtomicCommit)?;
    rustix::fs::renameat_with(
        commit_parent,
        source,
        commit_parent,
        target,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(|error| match error {
        rustix::io::Errno::EXIST => StagedCopyError::DestinationExists,
        rustix::io::Errno::XDEV => StagedCopyError::NonAtomicCommit,
        _ => StagedCopyError::CopyFailed(io::Error::from_raw_os_error(error.raw_os_error())),
    })
}

#[cfg(not(any(unix, windows)))]
pub(super) fn atomic_rename_noreplace(
    _parent: &Path,
    _staging: &Path,
    _destination: &Path,
    _commit_parent: &(),
) -> Result<(), StagedCopyError> {
    Err(StagedCopyError::NonAtomicCommit)
}

pub(super) struct StagingGuard<'a> {
    pub(super) path: &'a Path,
    pub(super) live: bool,
}

impl Drop for StagingGuard<'_> {
    fn drop(&mut self) {
        if self.live {
            let _ = fs::remove_dir_all(self.path);
        }
    }
}
