// SPDX-FileCopyrightText: 2026 cmdr-chara
// SPDX-License-Identifier: EUPL-1.2
//! Handle-relative mutations for adapter-owned transaction directories. Never
//! recurse through links, follow a replaced ancestor, or replace a destination.
use crate::secure_path::{checked_relative_names, SecurePathError};
use std::{fs, io, path::Path};

pub fn remove_owned_tree(root: &Path, relative: &Path) -> Result<(), SecurePathError> {
    platform::remove(root, relative)
}

/// Remove one ordinary file below a pinned parent without following links.
pub fn remove_owned_file(root: &Path, relative: &Path) -> Result<(), SecurePathError> {
    platform::remove_file(root, relative)
}

/// Unlink any non-directory leaf below a pinned, no-follow parent without a
/// kind check. Unlink never follows links and never destroys content behind
/// other hardlink names, so removing whatever leaf the name resolves to is
/// safe by construction; directories are refused by the syscall itself.
pub fn remove_owned_leaf(root: &Path, relative: &Path) -> Result<(), SecurePathError> {
    platform::remove_leaf(root, relative)
}

/// Remove a directory below its canonical parent without reopening the full
/// destination pathname or recursing through replaced links.
pub fn remove_owned_directory(path: &Path) -> Result<(), SecurePathError> {
    let parent = path.parent().ok_or(SecurePathError::Unsafe)?;
    let name = path.file_name().ok_or(SecurePathError::Unsafe)?;
    let parent = fs::canonicalize(parent)?;
    platform::remove(&parent, Path::new(name))
}
pub fn rename_owned_tree(root: &Path, from: &Path, to: &Path) -> Result<(), SecurePathError> {
    platform::rename(root, from, to)
}

/// Rename an ordinary file or directory without following or replacing links.
/// Cross-parent moves use handle-relative no-replace operations where supported.
pub fn rename_owned_entry(root: &Path, from: &Path, to: &Path) -> Result<(), SecurePathError> {
    platform::rename_entry(root, from, to)
}

/// Atomically replace one ordinary file with another inside the same pinned
/// parent. Replacement is explicit: callers must use the no-overwrite rename
/// when a collision is not part of the transaction format.
pub fn rename_owned_file_replace(
    root: &Path,
    from: &Path,
    to: &Path,
) -> Result<(), SecurePathError> {
    let source = checked_relative_names(from)?;
    let target = checked_relative_names(to)?;
    if source[..source.len() - 1] != target[..target.len() - 1] {
        return Err(SecurePathError::Unsupported);
    }
    platform::rename_file_replace(root, from, to)
}

#[cfg(unix)]
mod platform {
    use super::*;
    use rustix::{
        fd::OwnedFd,
        fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags},
    };
    use std::ffi::{CStr, OsString};
    fn error(e: rustix::io::Errno) -> SecurePathError {
        io::Error::from_raw_os_error(e.raw_os_error()).into()
    }
    fn directory_at(fd: &OwnedFd, name: &std::ffi::OsStr) -> Result<OwnedFd, SecurePathError> {
        fs::openat(
            fd,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(error)
    }
    fn parent(root: &Path, relative: &Path) -> Result<(OwnedFd, OsString), SecurePathError> {
        let names = checked_relative_names(relative)?;
        let mut directory = fs::open(
            root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(error)?;
        for name in &names[..names.len() - 1] {
            directory = directory_at(&directory, name)?;
        }
        Ok((directory, names.last().unwrap().clone()))
    }
    fn empty(
        directory: &OwnedFd,
        depth: usize,
        remaining: &mut usize,
        device: fs::Dev,
    ) -> Result<(), SecurePathError> {
        if depth > 128 {
            return Err(SecurePathError::TooLarge);
        }
        let entries = fs::Dir::read_from(directory).map_err(error)?;
        for entry in entries {
            let entry = entry.map_err(error)?;
            let name = entry.file_name();
            if name == c"." || name == c".." {
                continue;
            }
            *remaining = remaining.checked_sub(1).ok_or(SecurePathError::TooLarge)?;
            let metadata = fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW).map_err(error)?;
            if metadata.st_dev != device {
                return Err(SecurePathError::Unsafe);
            }
            if FileType::from_raw_mode(metadata.st_mode) == FileType::Directory {
                let child = fs::openat(
                    directory,
                    name,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(error)?;
                let opened = fs::fstat(&child).map_err(error)?;
                if opened.st_dev != metadata.st_dev || opened.st_ino != metadata.st_ino {
                    return Err(SecurePathError::Changed);
                }
                empty(&child, depth + 1, remaining, device)?;
                ensure_same(directory, name, &opened)?;
                fs::unlinkat(directory, name, AtFlags::REMOVEDIR).map_err(error)?;
            } else {
                // unlinkat removes the entry itself, including a symlink, never its target.
                fs::unlinkat(directory, name, AtFlags::empty()).map_err(error)?;
            }
        }
        Ok(())
    }
    fn ensure_same(
        parent: &OwnedFd,
        name: &CStr,
        expected: &fs::Stat,
    ) -> Result<(), SecurePathError> {
        let current = fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(error)?;
        if current.st_dev != expected.st_dev || current.st_ino != expected.st_ino {
            return Err(SecurePathError::Changed);
        }
        Ok(())
    }
    pub(super) fn remove(root: &Path, relative: &Path) -> Result<(), SecurePathError> {
        let (parent, name) = parent(root, relative)?;
        let child = directory_at(&parent, &name)?;
        let opened = fs::fstat(&child).map_err(error)?;
        let root = fs::fstat(&parent).map_err(error)?;
        if opened.st_dev != root.st_dev {
            return Err(SecurePathError::Unsafe);
        }
        empty(&child, 0, &mut 1_000_000, opened.st_dev)?;
        let current = fs::statat(&parent, &name, AtFlags::SYMLINK_NOFOLLOW).map_err(error)?;
        if current.st_dev != opened.st_dev || current.st_ino != opened.st_ino {
            return Err(SecurePathError::Changed);
        }
        fs::unlinkat(&parent, name, AtFlags::REMOVEDIR).map_err(error)?;
        fs::fsync(&parent).map_err(error)
    }
    pub(super) fn remove_file(root: &Path, relative: &Path) -> Result<(), SecurePathError> {
        let (parent, name) = parent(root, relative)?;
        let metadata = fs::statat(&parent, &name, AtFlags::SYMLINK_NOFOLLOW).map_err(error)?;
        if FileType::from_raw_mode(metadata.st_mode) != FileType::RegularFile
            || metadata.st_nlink != 1
        {
            return Err(SecurePathError::Unsafe);
        }
        fs::unlinkat(&parent, &name, AtFlags::empty()).map_err(error)?;
        fs::fsync(&parent).map_err(error)
    }
    pub(super) fn remove_leaf(root: &Path, relative: &Path) -> Result<(), SecurePathError> {
        let (parent, name) = parent(root, relative)?;
        fs::unlinkat(&parent, &name, AtFlags::empty()).map_err(error)?;
        fs::fsync(&parent).map_err(error)
    }

    fn rename_impl(
        root: &Path,
        from: &Path,
        to: &Path,
        require_directory: bool,
    ) -> Result<(), SecurePathError> {
        let (source, source_name) = parent(root, from)?;
        let (target, target_name) = parent(root, to)?;
        let _ordinary_directory = if require_directory {
            Some(directory_at(&source, &source_name)?)
        } else {
            None
        };
        let metadata =
            fs::statat(&source, &source_name, AtFlags::SYMLINK_NOFOLLOW).map_err(error)?;
        let kind = FileType::from_raw_mode(metadata.st_mode);
        if if require_directory {
            kind != FileType::Directory
        } else {
            kind != FileType::Directory && kind != FileType::RegularFile
        } {
            return Err(SecurePathError::Unsafe);
        }
        fs::renameat_with(
            &source,
            source_name,
            &target,
            target_name,
            RenameFlags::NOREPLACE,
        )
        .map_err(error)?;
        fs::fsync(&source).map_err(error)?;
        fs::fsync(&target).map_err(error)
    }
    pub(super) fn rename(root: &Path, from: &Path, to: &Path) -> Result<(), SecurePathError> {
        rename_impl(root, from, to, true)
    }
    pub(super) fn rename_entry(root: &Path, from: &Path, to: &Path) -> Result<(), SecurePathError> {
        rename_impl(root, from, to, false)
    }
    pub(super) fn rename_file_replace(
        root: &Path,
        from: &Path,
        to: &Path,
    ) -> Result<(), SecurePathError> {
        let (parent, source_name) = parent(root, from)?;
        let target_name = checked_relative_names(to)?.last().unwrap().clone();
        let metadata =
            fs::statat(&parent, &source_name, AtFlags::SYMLINK_NOFOLLOW).map_err(error)?;
        if FileType::from_raw_mode(metadata.st_mode) != FileType::RegularFile
            || metadata.st_nlink != 1
        {
            return Err(SecurePathError::Unsafe);
        }
        fs::renameat(&parent, &source_name, &parent, &target_name).map_err(error)?;
        fs::fsync(&parent).map_err(error)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn replaced_parent_never_redirects_descriptor_relative_cleanup() {
            let dir = tempfile::tempdir().unwrap();
            let managed = dir.path().join("managed");
            let outside = dir.path().join("outside");
            std::fs::create_dir(&managed).unwrap();
            std::fs::create_dir(&outside).unwrap();
            std::fs::create_dir(managed.join("stage")).unwrap();
            std::fs::write(managed.join("stage/work"), b"partial").unwrap();
            std::fs::write(outside.join("preserved"), b"original").unwrap();
            let (pinned, _) = parent(dir.path(), Path::new("managed/stage")).unwrap();
            std::fs::rename(&managed, dir.path().join("moved")).unwrap();
            std::os::unix::fs::symlink(&outside, &managed).unwrap();
            let child = directory_at(&pinned, std::ffi::OsStr::new("stage")).unwrap();
            let dev = fs::fstat(&child).unwrap().st_dev;
            empty(&child, 0, &mut 100, dev).unwrap();
            assert_eq!(
                std::fs::read(outside.join("preserved")).unwrap(),
                b"original"
            );
            assert!(dir
                .path()
                .join("moved/stage")
                .read_dir()
                .unwrap()
                .next()
                .is_none());
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use fence_windows::{DirectoryHandle, MutationRoot, NodeKind};
    use std::{ffi::OsString, fs};
    fn error(e: fence_windows::WindowsError) -> SecurePathError {
        io::Error::other(e.to_string()).into()
    }
    // Pin every ordinary parent without FILE_SHARE_DELETE through the shared
    // ancestor-pinning API. This also protects cross-parent renames from
    // ancestor replacement on Windows.
    fn parents(
        root: &Path,
        relative: &Path,
    ) -> Result<(crate::AncestorPins, std::path::PathBuf, OsString), SecurePathError> {
        let pins = crate::pin_mutation_ancestors(root, relative)?;
        let path = pins.parent_path().to_owned();
        let name = pins.leaf_name().clone();
        Ok((pins, path, name))
    }
    fn empty(
        directory: &DirectoryHandle,
        depth: usize,
        remaining: &mut usize,
    ) -> Result<(), SecurePathError> {
        if depth > 128 {
            return Err(SecurePathError::TooLarge);
        }
        for entry in directory.entries().map_err(error)? {
            *remaining = remaining.checked_sub(1).ok_or(SecurePathError::TooLarge)?;
            if entry.reparse_tag.is_none() && entry.attributes & 0x10 != 0 {
                let child = directory
                    .open_mutation_directory(&entry.name)
                    .map_err(error)?;
                empty(&child, depth + 1, remaining)?;
                drop(child);
            }
            directory.remove_child(&entry.name).map_err(error)?;
        }
        Ok(())
    }
    pub(super) fn remove(root: &Path, relative: &Path) -> Result<(), SecurePathError> {
        let (_pins, parent, name) = parents(root, relative)?;
        let directory = MutationRoot::open(&parent).map_err(error)?;
        let child = directory
            .directory()
            .open_mutation_directory(&name)
            .map_err(error)?;
        empty(&child, 0, &mut 1_000_000)?;
        drop(child);
        directory.directory().remove_child(&name).map_err(error)
    }
    pub(super) fn remove_file(root: &Path, relative: &Path) -> Result<(), SecurePathError> {
        let (pins, parent, name) = parents(root, relative)?;
        let source = pins
            .parent_directory()
            .open_named_child(&name)
            .map_err(error)?;
        if source.metadata().kind != NodeKind::RegularFile || source.metadata().link_count != 1 {
            return Err(SecurePathError::Unsafe);
        }
        drop(source);
        MutationRoot::open(&parent)
            .map_err(error)?
            .directory()
            .remove_child(&name)
            .map_err(error)
    }
    pub(super) fn remove_leaf(root: &Path, relative: &Path) -> Result<(), SecurePathError> {
        let (_pins, parent, name) = parents(root, relative)?;
        MutationRoot::open(&parent)
            .map_err(error)?
            .directory()
            .remove_child(&name)
            .map_err(error)
    }
    fn rename_impl(
        root: &Path,
        from: &Path,
        to: &Path,
        require_directory: bool,
    ) -> Result<(), SecurePathError> {
        let (source_pins, source_parent, source_name) = parents(root, from)?;
        let (_target_pins, target_parent, target_name) = parents(root, to)?;
        let source = source_pins
            .parent_directory()
            .open_named_child(&source_name)
            .map_err(error)?;
        let kind = source.metadata().kind;
        if if require_directory {
            kind != NodeKind::Directory
        } else {
            kind != NodeKind::Directory && kind != NodeKind::RegularFile
        } {
            return Err(SecurePathError::Unsafe);
        }
        drop(source);
        let target = target_parent.join(&target_name);
        match fs::symlink_metadata(&target) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
            Ok(_) => return Err(SecurePathError::Unsafe),
        }
        if source_parent == target_parent {
            MutationRoot::open(&source_parent)
                .map_err(error)?
                .directory()
                .rename_child_noreplace(&source_name, &target_name)
                .map_err(error)
        } else {
            // Cross-parent moves go through NtSetInformationFile with the pinned
            // destination directory as RootDirectory. Both ancestor chains stay
            // pinned without delete sharing for the whole operation, the moving
            // node is opened relative to its pinned parent, and the rename never
            // follows reparse points nor replaces an existing destination.
            let kind = if require_directory { Some(true) } else { None };
            deltamod_windows_cross_rename::rename_across_directories_noreplace(
                &source_parent,
                &source_name,
                &target_parent,
                &target_name,
                kind,
            )
            .map_err(|rename_error| io::Error::other(rename_error.to_string()).into())
        }
    }
    pub(super) fn rename(root: &Path, from: &Path, to: &Path) -> Result<(), SecurePathError> {
        rename_impl(root, from, to, true)
    }
    pub(super) fn rename_entry(root: &Path, from: &Path, to: &Path) -> Result<(), SecurePathError> {
        rename_impl(root, from, to, false)
    }
    pub(super) fn rename_file_replace(
        root: &Path,
        from: &Path,
        to: &Path,
    ) -> Result<(), SecurePathError> {
        let (source_pins, parent, source_name) = parents(root, from)?;
        let target_name = checked_relative_names(to)?.last().unwrap().clone();
        let source = source_pins
            .parent_directory()
            .open_named_child(&source_name)
            .map_err(error)?;
        if source.metadata().kind != NodeKind::RegularFile || source.metadata().link_count != 1 {
            return Err(SecurePathError::Unsafe);
        }
        drop(source);
        MutationRoot::open(&parent)
            .map_err(error)?
            .directory()
            .replace_child(&source_name, &target_name)
            .map_err(error)
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use super::*;
    pub(super) fn remove(_: &Path, _: &Path) -> Result<(), SecurePathError> {
        Err(SecurePathError::Unsupported)
    }
    pub(super) fn remove_file(_: &Path, _: &Path) -> Result<(), SecurePathError> {
        Err(SecurePathError::Unsupported)
    }
    pub(super) fn remove_leaf(_: &Path, _: &Path) -> Result<(), SecurePathError> {
        Err(SecurePathError::Unsupported)
    }
    pub(super) fn rename(_: &Path, _: &Path, _: &Path) -> Result<(), SecurePathError> {
        Err(SecurePathError::Unsupported)
    }
    pub(super) fn rename_entry(_: &Path, _: &Path, _: &Path) -> Result<(), SecurePathError> {
        Err(SecurePathError::Unsupported)
    }
    pub(super) fn rename_file_replace(_: &Path, _: &Path, _: &Path) -> Result<(), SecurePathError> {
        Err(SecurePathError::Unsupported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn renames_never_overwrite_an_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["from", "to", "nested"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        fs::write(dir.path().join("from/preserved"), b"original").unwrap();
        assert!(rename_owned_tree(dir.path(), Path::new("from"), Path::new("to")).is_err());
        rename_owned_tree(dir.path(), Path::new("from"), Path::new("nested/moved")).unwrap();
        assert_eq!(
            fs::read(dir.path().join("nested/moved/preserved")).unwrap(),
            b"original"
        );
        remove_owned_tree(dir.path(), Path::new("nested/moved")).unwrap();
        assert!(dir.path().join("nested").exists());
        assert!(remove_owned_tree(dir.path(), Path::new(".")).is_err());
    }
    #[test]
    fn canonical_parent_cleanup_removes_only_the_named_directory() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("parent")).unwrap();
        fs::create_dir(dir.path().join("parent/managed")).unwrap();
        fs::write(dir.path().join("parent/managed/partial"), b"partial").unwrap();
        fs::write(dir.path().join("parent/preserved"), b"preserved").unwrap();
        remove_owned_directory(&dir.path().join("parent/managed")).unwrap();
        assert!(!dir.path().join("parent/managed").exists());
        assert_eq!(
            fs::read(dir.path().join("parent/preserved")).unwrap(),
            b"preserved"
        );
        fs::write(dir.path().join("file"), b"file").unwrap();
        assert!(remove_owned_directory(&dir.path().join("file")).is_err());
    }

    #[test]
    fn file_cleanup_removes_only_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("partial"), b"partial").unwrap();
        remove_owned_file(dir.path(), Path::new("partial")).unwrap();
        assert!(!dir.path().join("partial").exists());
        fs::create_dir(dir.path().join("directory")).unwrap();
        assert!(remove_owned_file(dir.path(), Path::new("directory")).is_err());
        assert!(dir.path().join("directory").is_dir());
        fs::write(dir.path().join("victim"), b"victim").unwrap();
        fs::hard_link(dir.path().join("victim"), dir.path().join("linked")).unwrap();
        assert!(remove_owned_file(dir.path(), Path::new("linked")).is_err());
        assert_eq!(fs::read(dir.path().join("victim")).unwrap(), b"victim");
        assert!(dir.path().join("linked").exists());
    }

    #[test]
    fn leaf_cleanup_unlinks_links_and_hardlink_names_but_not_directories() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("victim"), b"victim").unwrap();
        fs::hard_link(dir.path().join("victim"), dir.path().join("alias")).unwrap();
        remove_owned_leaf(dir.path(), Path::new("alias")).unwrap();
        assert!(!dir.path().join("alias").exists());
        assert_eq!(fs::read(dir.path().join("victim")).unwrap(), b"victim");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path().join("victim"), dir.path().join("link")).unwrap();
            remove_owned_leaf(dir.path(), Path::new("link")).unwrap();
            assert!(!dir.path().join("link").exists());
            assert_eq!(fs::read(dir.path().join("victim")).unwrap(), b"victim");
        }

        fs::create_dir(dir.path().join("directory")).unwrap();
        assert!(remove_owned_leaf(dir.path(), Path::new("directory")).is_err());
        assert!(dir.path().join("directory").is_dir());

        let managed = dir.path().join("managed");
        let outside = dir.path().join("outside");
        fs::create_dir(&managed).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(managed.join("leaf"), b"leaf").unwrap();
        fs::write(outside.join("preserved"), b"preserved").unwrap();
        fs::rename(&managed, dir.path().join("moved")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &managed).unwrap();
        #[cfg(unix)]
        assert!(remove_owned_leaf(&managed, Path::new("leaf")).is_err());
        assert_eq!(fs::read(outside.join("preserved")).unwrap(), b"preserved");
    }

    #[test]
    fn file_replacement_requires_one_parent_and_a_regular_source() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("from"), b"new").unwrap();
        fs::write(dir.path().join("to"), b"old").unwrap();
        rename_owned_file_replace(dir.path(), Path::new("from"), Path::new("to")).unwrap();
        assert!(!dir.path().join("from").exists());
        assert_eq!(fs::read(dir.path().join("to")).unwrap(), b"new");

        fs::create_dir(dir.path().join("nested")).unwrap();
        fs::write(dir.path().join("nested/from"), b"nested").unwrap();
        assert!(
            rename_owned_file_replace(dir.path(), Path::new("nested/from"), Path::new("to"))
                .is_err()
        );
        fs::create_dir(dir.path().join("directory")).unwrap();
        assert!(
            rename_owned_file_replace(dir.path(), Path::new("directory"), Path::new("to")).is_err()
        );
        fs::write(dir.path().join("victim"), b"victim").unwrap();
        fs::hard_link(dir.path().join("victim"), dir.path().join("linked")).unwrap();
        assert!(
            rename_owned_file_replace(dir.path(), Path::new("linked"), Path::new("to")).is_err()
        );
        assert_eq!(fs::read(dir.path().join("to")).unwrap(), b"new");
    }

    #[test]
    fn file_renames_never_overwrite_an_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("from"), b"new").unwrap();
        fs::write(dir.path().join("to"), b"preserved").unwrap();
        assert!(rename_owned_entry(dir.path(), Path::new("from"), Path::new("to")).is_err());
        assert_eq!(fs::read(dir.path().join("to")).unwrap(), b"preserved");
        rename_owned_entry(dir.path(), Path::new("from"), Path::new("moved")).unwrap();
        assert_eq!(fs::read(dir.path().join("moved")).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn linked_rename_sources_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("target"), b"content").unwrap();
        std::os::unix::fs::symlink(dir.path().join("target"), dir.path().join("link")).unwrap();
        assert!(rename_owned_entry(dir.path(), Path::new("link"), Path::new("moved")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn links_in_the_tree_are_unlinked_but_never_traversed() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("stage")).unwrap();
        fs::create_dir(dir.path().join("outside")).unwrap();
        fs::write(dir.path().join("outside/preserved"), b"original").unwrap();
        std::os::unix::fs::symlink(dir.path().join("outside"), dir.path().join("stage/link"))
            .unwrap();
        remove_owned_tree(dir.path(), Path::new("stage")).unwrap();
        assert_eq!(
            fs::read(dir.path().join("outside/preserved")).unwrap(),
            b"original"
        );
    }
}
