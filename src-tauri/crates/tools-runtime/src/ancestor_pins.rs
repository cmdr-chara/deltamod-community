// SPDX-FileCopyrightText: 2026 cmdr-chara
// SPDX-License-Identifier: EUPL-1.2
//! Ancestor pinning for Windows mutation transactions. Holding these pins keeps
//! every ancestor of a mutation target open without delete sharing, so no
//! component of the pinned chain can be renamed, deleted, or replaced while a
//! handle-relative operation resolves the leaf through the pinned parent.
#![cfg(windows)]

use crate::secure_path::{checked_relative_names, SecurePathError};
use fence_windows::RootHandle;
use std::{ffi::OsString, path::Path, path::PathBuf};

fn error(e: fence_windows::WindowsError) -> SecurePathError {
    std::io::Error::other(e.to_string()).into()
}

/// Held pins for every ancestor of one mutation target. The guards are opaque:
/// dropping them releases the no-delete sharing that protects the chain.
#[derive(Debug)]
pub struct AncestorPins {
    pins: Vec<RootHandle>,
    parent_path: PathBuf,
    leaf_name: OsString,
}

impl AncestorPins {
    /// Path of the pinned parent directory, stable while the pins are held.
    pub fn parent_path(&self) -> &Path {
        &self.parent_path
    }

    /// Final component below the pinned parent.
    pub fn leaf_name(&self) -> &OsString {
        &self.leaf_name
    }

    /// Pinned parent directory for crate-internal leaf inspection.
    pub(crate) fn parent_directory(&self) -> &fence_windows::DirectoryHandle {
        self.pins.last().unwrap().directory()
    }
}

/// Pin `root` and every ancestor component of `relative` below it without
/// delete sharing. Each component is opened no-follow through its pinned parent
/// and then re-opened by path; a mismatching identity fails closed because the
/// path could have been swapped between the two opens.
///
/// Callers must keep the returned pins alive for the whole mutation. While they
/// are held, opening the parent or leaf by the returned path cannot be
/// redirected by replacing any pinned ancestor.
pub fn pin_mutation_ancestors(
    root: &Path,
    relative: &Path,
) -> Result<AncestorPins, SecurePathError> {
    let names = checked_relative_names(relative)?;
    let mut pins = vec![RootHandle::open(root).map_err(error)?];
    let mut path = root.to_owned();
    for name in &names[..names.len() - 1] {
        let child = pins
            .last()
            .unwrap()
            .directory()
            .open_named_child(name)
            .map_err(error)?
            .into_directory()
            .map_err(error)?;
        path.push(name);
        // Keep the no-follow child open until the path-based pin is checked.
        // RootHandle intentionally resolves its selected root, so discarding
        // child here would leave a junction-replacement race between opens.
        let pinned = RootHandle::open(&path).map_err(error)?;
        if child.metadata().identity != pinned.directory().metadata().identity {
            return Err(SecurePathError::Changed);
        }
        pins.push(pinned);
    }
    Ok(AncestorPins {
        pins,
        parent_path: path,
        leaf_name: names.last().unwrap().clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn pins_keep_the_parent_path_stable() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("a/b")).unwrap();
        fs::write(dir.path().join("a/b/leaf"), b"x").unwrap();
        let pins = pin_mutation_ancestors(dir.path(), Path::new("a/b/leaf")).unwrap();
        assert_eq!(pins.parent_path(), dir.path().join("a/b").as_path());
        assert_eq!(pins.leaf_name().to_string_lossy(), "leaf");
    }

    #[test]
    fn pinning_rejects_traversal_components() {
        let dir = tempfile::tempdir().unwrap();
        assert!(pin_mutation_ancestors(dir.path(), Path::new("../outside")).is_err());
        assert!(pin_mutation_ancestors(dir.path(), Path::new("./leaf")).is_err());
    }
}
