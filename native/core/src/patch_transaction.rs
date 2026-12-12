use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use thiserror::Error;

const MAX_OPERATIONS: usize = 10_000;
const MAX_STRING_BYTES: usize = 32_768;
const MAX_JOURNAL_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum TransactionError {
    #[error("The patch recovery journal is invalid; no game files were changed.")]
    Invalid,
    #[error("The patch recovery journal could not be read or written safely.")]
    Io(#[from] io::Error),
    #[error("The transaction backup is missing: {0}")]
    MissingBackup(String),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Journal {
    #[serde(rename = "schemaVersion")]
    pub schema_version: u8,
    #[serde(rename = "transactionId")]
    pub transaction_id: String,
    pub state: String,
    #[serde(rename = "startedAt", default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(
        rename = "completedAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub completed_at: Option<String>,
    pub operations: Vec<Operation>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Operation {
    #[serde(rename = "type")]
    pub kind: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<String>,
    pub state: String,
}

fn normalized_relative(value: &str) -> Result<PathBuf, TransactionError> {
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

fn normalized_relative_name(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn relative(root: &Path, value: &str) -> Result<PathBuf, TransactionError> {
    let result = root.join(normalized_relative(value)?);
    if !result.starts_with(root) {
        return Err(TransactionError::Invalid);
    }
    Ok(result)
}

fn create_missing_parents(root: &Path, relative: &Path) -> Result<(), TransactionError> {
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

fn regular(path: &Path) -> Result<fs::Metadata, TransactionError> {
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

fn safe_parent(path: &Path) -> Result<(), TransactionError> {
    let parent = path.parent().ok_or(TransactionError::Invalid)?;
    let metadata = fs::symlink_metadata(parent).map_err(TransactionError::Io)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(TransactionError::Invalid);
    }
    Ok(())
}

fn valid_transaction_id(value: &str) -> bool {
    let Some((timestamp, process)) = value.split_once('-') else {
        return false;
    };
    !timestamp.is_empty()
        && !process.is_empty()
        && timestamp.bytes().all(|byte| byte.is_ascii_digit())
        && process.bytes().all(|byte| byte.is_ascii_digit())
}

fn nearest_existing_ancestor(path: &Path) -> Result<PathBuf, TransactionError> {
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

fn validate_existing_ancestors(canonical_root: &Path, path: &Path) -> Result<(), TransactionError> {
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

pub fn validate(journal: &Journal, game_root: &Path) -> Result<(), TransactionError> {
    if journal.schema_version != 1
        || journal.transaction_id.len() > MAX_STRING_BYTES
        || !valid_transaction_id(&journal.transaction_id)
        || journal.operations.len() > MAX_OPERATIONS
        || !["patching", "patched"].contains(&journal.state.as_str())
    {
        return Err(TransactionError::Invalid);
    }
    let backup_root = relative(
        game_root,
        &format!(
            ".deltamod-community-patch-backups/{}",
            journal.transaction_id
        ),
    )?;
    let canonical_root = fs::canonicalize(game_root)?;
    validate_existing_ancestors(&canonical_root, &backup_root)?;
    let mut targets = std::collections::HashSet::new();
    let mut backups = std::collections::HashSet::new();
    for operation in &journal.operations {
        if !["restore", "remove"].contains(&operation.kind.as_str())
            || !["pending", "applied"].contains(&operation.state.as_str())
        {
            return Err(TransactionError::Invalid);
        }
        let target = relative(game_root, &operation.target)?;
        let target_key = if cfg!(windows) {
            target.to_string_lossy().to_lowercase()
        } else {
            target.to_string_lossy().into_owned()
        };
        if !targets.insert(target_key) {
            return Err(TransactionError::Invalid);
        }
        safe_parent(&target)?;
        validate_existing_ancestors(&canonical_root, &target)?;
        if operation.kind == "restore" {
            let backup_name = operation
                .backup
                .as_deref()
                .ok_or(TransactionError::Invalid)?;
            let backup = relative(&backup_root, backup_name)?;
            let backup_key = if cfg!(windows) {
                backup.to_string_lossy().to_lowercase()
            } else {
                backup.to_string_lossy().into_owned()
            };
            if !backups.insert(backup_key) {
                return Err(TransactionError::Invalid);
            }
            validate_existing_ancestors(&canonical_root, &backup)?;
            if let Some(parent) = backup.parent() {
                match fs::symlink_metadata(parent) {
                    Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                        return Err(TransactionError::Invalid)
                    }
                    Ok(_) => {}
                    Err(error)
                        if error.kind() == io::ErrorKind::NotFound
                            && operation.state == "pending" => {}
                    Err(error) => return Err(TransactionError::Io(error)),
                }
            }
        } else if operation.backup.is_some() {
            return Err(TransactionError::Invalid);
        }
    }
    Ok(())
}

fn journal_backup_path(path: &Path) -> PathBuf {
    path.with_extension("json.bak")
}

#[cfg(unix)]
fn sync_parent(path: &Path) -> Result<(), TransactionError> {
    let parent = path.parent().ok_or(TransactionError::Invalid)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_parent(_path: &Path) -> Result<(), TransactionError> {
    Ok(())
}

fn object_exists(path: &Path) -> Result<bool, TransactionError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(TransactionError::Io(error)),
    }
}

#[cfg(unix)]
type JournalIdentity = (u64, u64);
#[cfg(windows)]
type JournalIdentity = fence_windows::FileIdentity;
#[cfg(not(any(unix, windows)))]
type JournalIdentity = ();

#[derive(Clone, Debug, Eq, PartialEq)]
struct JournalSnapshot {
    identity: JournalIdentity,
    len: u64,
    modified: Option<SystemTime>,
    links: u64,
}

#[cfg(unix)]
fn journal_identity(metadata: &fs::Metadata) -> JournalIdentity {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

#[cfg(unix)]
fn journal_link_count(metadata: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.nlink()
}

#[cfg(windows)]
fn journal_link_count(_metadata: &fs::Metadata, link_count: u32) -> u64 {
    u64::from(link_count)
}

#[cfg(not(any(unix, windows)))]
fn journal_identity(_metadata: &fs::Metadata) -> JournalIdentity {}

#[cfg(not(any(unix, windows)))]
fn journal_link_count(_metadata: &fs::Metadata) -> u64 {
    1
}

#[cfg(windows)]
fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_attributes() & 0x400 != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_metadata: &fs::Metadata) -> bool {
    false
}

fn validate_journal_metadata(metadata: &fs::Metadata) -> Result<(), TransactionError> {
    if !metadata.is_file() || metadata.file_type().is_symlink() || is_reparse_point(metadata) {
        return Err(TransactionError::Invalid);
    }
    if metadata.len() > MAX_JOURNAL_BYTES {
        return Err(TransactionError::Invalid);
    }
    Ok(())
}

#[cfg(unix)]
fn journal_snapshot(metadata: &fs::Metadata) -> Result<JournalSnapshot, TransactionError> {
    validate_journal_metadata(metadata)?;
    let links = journal_link_count(metadata);
    if links != 1 {
        return Err(TransactionError::Invalid);
    }
    Ok(JournalSnapshot {
        identity: journal_identity(metadata),
        len: metadata.len(),
        modified: metadata.modified().ok(),
        links,
    })
}

#[cfg(windows)]
fn journal_snapshot(
    metadata: &fs::Metadata,
    identity: JournalIdentity,
    link_count: u32,
) -> Result<JournalSnapshot, TransactionError> {
    validate_journal_metadata(metadata)?;
    let links = journal_link_count(metadata, link_count);
    if links != 1 {
        return Err(TransactionError::Invalid);
    }
    Ok(JournalSnapshot {
        identity,
        len: metadata.len(),
        modified: metadata.modified().ok(),
        links,
    })
}

#[cfg(not(any(unix, windows)))]
fn journal_snapshot(metadata: &fs::Metadata) -> Result<JournalSnapshot, TransactionError> {
    validate_journal_metadata(metadata)?;
    Ok(JournalSnapshot {
        identity: journal_identity(metadata),
        len: metadata.len(),
        modified: metadata.modified().ok(),
        links: journal_link_count(metadata),
    })
}

struct OpenedJournal {
    file: File,
    #[cfg(windows)]
    node: fence_windows::NodeHandle,
}

#[cfg(unix)]
fn open_journal_file(path: &Path) -> Result<(OpenedJournal, JournalSnapshot), TransactionError> {
    let file = File::open(path)?;
    let snapshot = journal_snapshot(&file.metadata()?)?;
    Ok((OpenedJournal { file }, snapshot))
}

#[cfg(windows)]
fn windows_node_metadata(path: &Path) -> Result<fence_windows::NodeMetadata, TransactionError> {
    use fence_windows::RootHandle;
    let parent = path.parent().ok_or(TransactionError::Invalid)?;
    let name = path.file_name().ok_or(TransactionError::Invalid)?;
    let root = RootHandle::open(parent).map_err(|error| io::Error::other(error.to_string()))?;
    let node = root
        .directory()
        .open_named_child(name)
        .map_err(|error| io::Error::other(error.to_string()))?;
    Ok(node.metadata())
}

#[cfg(windows)]
fn open_journal_file(path: &Path) -> Result<(OpenedJournal, JournalSnapshot), TransactionError> {
    use fence_windows::{NodeKind, RootHandle};

    let parent = path.parent().ok_or(TransactionError::Invalid)?;
    let name = path.file_name().ok_or(TransactionError::Invalid)?;
    let root = RootHandle::open(parent).map_err(|error| io::Error::other(error.to_string()))?;
    let node = root
        .directory()
        .open_named_child(name)
        .map_err(|error| io::Error::other(error.to_string()))?;
    let native = node.metadata();
    if native.kind != NodeKind::RegularFile
        || native.link_count != 1
        || native.size > MAX_JOURNAL_BYTES
    {
        return Err(TransactionError::Invalid);
    }
    let file = node
        .try_clone_file()
        .map_err(|error| io::Error::other(error.to_string()))?;
    let metadata = file.metadata()?;
    if metadata.len() != native.size {
        return Err(TransactionError::Invalid);
    }
    let snapshot = journal_snapshot(&metadata, native.identity, native.link_count)?;
    Ok((OpenedJournal { file, node }, snapshot))
}

#[cfg(not(any(unix, windows)))]
fn open_journal_file(path: &Path) -> Result<(OpenedJournal, JournalSnapshot), TransactionError> {
    let file = File::open(path)?;
    let snapshot = journal_snapshot(&file.metadata()?)?;
    Ok((OpenedJournal { file }, snapshot))
}

#[cfg(unix)]
fn opened_journal_snapshot(file: &File) -> Result<JournalSnapshot, TransactionError> {
    journal_snapshot(&file.metadata()?)
}

#[cfg(windows)]
fn opened_journal_snapshot(opened: &OpenedJournal) -> Result<JournalSnapshot, TransactionError> {
    let native = opened
        .node
        .refresh_metadata()
        .map_err(|error| io::Error::other(error.to_string()))?;
    opened
        .node
        .verify_path_identity()
        .map_err(|error| io::Error::other(error.to_string()))?;
    if native.link_count != 1 || native.size > MAX_JOURNAL_BYTES {
        return Err(TransactionError::Invalid);
    }
    journal_snapshot(&opened.file.metadata()?, native.identity, native.link_count)
}

#[cfg(not(any(unix, windows)))]
fn opened_journal_snapshot(file: &File) -> Result<JournalSnapshot, TransactionError> {
    journal_snapshot(&file.metadata()?)
}

#[cfg(any(unix, not(any(unix, windows))))]
fn journal_path_snapshot(path: &Path) -> Result<JournalSnapshot, TransactionError> {
    journal_snapshot(&fs::symlink_metadata(path)?)
}

#[cfg(windows)]
fn journal_path_snapshot(path: &Path) -> Result<JournalSnapshot, TransactionError> {
    let metadata = fs::symlink_metadata(path)?;
    let native = windows_node_metadata(path)?;
    if native.kind != fence_windows::NodeKind::RegularFile {
        return Err(TransactionError::Invalid);
    }
    journal_snapshot(&metadata, native.identity, native.link_count)
}

fn read_journal_file(path: &Path) -> Result<Journal, TransactionError> {
    let before = journal_path_snapshot(path)?;
    let (mut opened, opened_before) = open_journal_file(path)?;
    if opened_before != before {
        return Err(TransactionError::Invalid);
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut opened.file)
        .take(MAX_JOURNAL_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_JOURNAL_BYTES {
        return Err(TransactionError::Invalid);
    }
    #[cfg(windows)]
    let opened_after = opened_journal_snapshot(&opened)?;
    #[cfg(not(windows))]
    let opened_after = opened_journal_snapshot(&opened.file)?;
    let after = journal_path_snapshot(path)?;
    if opened_after != before || after != before {
        return Err(TransactionError::Invalid);
    }
    serde_json::from_slice(&bytes).map_err(|_| TransactionError::Invalid)
}

pub fn load_journal(path: &Path) -> Result<Option<Journal>, TransactionError> {
    let backup = journal_backup_path(path);
    if !object_exists(path)? {
        if !object_exists(&backup)? {
            return Ok(None);
        }
        journal_path_snapshot(&backup)?;
        fs::rename(&backup, path)?;
        sync_parent(path)?;
    }
    let journal = read_journal_file(path)?;
    if object_exists(&backup)? {
        let _ = fs::remove_file(&backup);
        let _ = sync_parent(path);
    }
    Ok(Some(journal))
}

pub fn write_journal(path: &Path, journal: &Journal) -> Result<(), TransactionError> {
    let bytes = serde_json::to_vec(journal).map_err(|_| TransactionError::Invalid)?;
    let parent = path.parent().ok_or(TransactionError::Invalid)?;
    fs::create_dir_all(parent)?;
    let temp = path.with_extension("json.tmp");
    let backup = journal_backup_path(path);

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    file.write_all(&bytes)?;
    file.flush()?;
    file.sync_all()?;
    drop(file);

    if !object_exists(path)? && object_exists(&backup)? {
        journal_path_snapshot(&backup)?;
        fs::rename(&backup, path)?;
        sync_parent(path)?;
    }

    if !object_exists(path)? {
        fs::rename(&temp, path)?;
        if let Err(error) = sync_parent(path) {
            let _ = fs::remove_file(path);
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        return Ok(());
    }

    if object_exists(&backup)? {
        fs::remove_file(&backup)?;
    }
    journal_path_snapshot(path)?;
    fs::rename(path, &backup)?;
    if let Err(error) = sync_parent(path) {
        let _ = fs::rename(&backup, path);
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::rename(&backup, path);
        let _ = fs::remove_file(&temp);
        return Err(TransactionError::Io(error));
    }

    // Once the new primary exists, an fsync failure is no longer a failed
    // transaction: the synced backup remains a recoverable fallback.
    if sync_parent(path).is_ok() {
        let _ = fs::remove_file(&backup);
        let _ = sync_parent(path);
    }
    Ok(())
}

pub fn backup(
    game_root: &Path,
    journal_path: &Path,
    journal: &mut Journal,
    target_name: &str,
) -> Result<(), TransactionError> {
    validate(journal, game_root)?;
    let target_relative = normalized_relative(target_name)?;
    let target = game_root.join(&target_relative);
    let target_name = normalized_relative_name(&target_relative);
    if let Some(parent) = target_relative.parent() {
        create_missing_parents(game_root, parent)?;
    }
    let backup_root = relative(
        game_root,
        &format!(
            ".deltamod-community-patch-backups/{}",
            journal.transaction_id
        ),
    )?;
    let target_exists = match fs::symlink_metadata(&target) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(TransactionError::Invalid);
            }
            #[cfg(unix)]
            if std::os::unix::fs::MetadataExt::nlink(&metadata) != 1 {
                return Err(TransactionError::Invalid);
            }
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(TransactionError::Io(error)),
    };
    let operation = if target_exists {
        let backup_name = target_name.to_owned();
        Operation {
            kind: "restore".into(),
            target: target_name.clone(),
            backup: Some(backup_name.clone()),
            state: "pending".into(),
        }
    } else {
        Operation {
            kind: "remove".into(),
            target: target_name.clone(),
            backup: None,
            state: "applied".into(),
        }
    };
    journal.operations.push(operation);
    validate(journal, game_root)?;
    let mut backup_parent_relative =
        PathBuf::from(".deltamod-community-patch-backups").join(&journal.transaction_id);
    if let Some(parent) = target_relative.parent() {
        backup_parent_relative.push(parent);
    }
    create_missing_parents(game_root, &backup_parent_relative)?;
    write_journal(journal_path, journal)?;
    if target_exists {
        let backup = backup_root.join(&target_relative);
        if fs::symlink_metadata(&backup).is_ok() {
            return Err(TransactionError::Invalid);
        }
        safe_parent(&target)?;
        fs::rename(&target, &backup)?;
        journal
            .operations
            .last_mut()
            .ok_or(TransactionError::Invalid)?
            .state = "applied".into();
        write_journal(journal_path, journal)?;
    }
    Ok(())
}

pub fn restore(
    game_root: &Path,
    journal_path: &Path,
    journal: &mut Journal,
) -> Result<(), TransactionError> {
    validate(journal, game_root)?;
    let backup_root = relative(
        game_root,
        &format!(
            ".deltamod-community-patch-backups/{}",
            journal.transaction_id
        ),
    )?;
    while let Some(operation) = journal.operations.last().cloned() {
        let target = relative(game_root, &operation.target)?;
        if operation.kind == "restore" {
            let backup_name = operation
                .backup
                .as_deref()
                .ok_or(TransactionError::Invalid)?;
            let backup = relative(&backup_root, backup_name)?;
            let backup_missing = match fs::symlink_metadata(&backup) {
                Ok(_) => false,
                Err(error) if error.kind() == io::ErrorKind::NotFound => true,
                Err(error) => return Err(TransactionError::Io(error)),
            };
            if backup_missing {
                if operation.state == "pending" {
                    journal.operations.pop();
                    write_journal(journal_path, journal)?;
                    continue;
                }
                return Err(TransactionError::MissingBackup(backup_name.into()));
            }
            regular(&backup)?;
            if let Ok(metadata) = fs::symlink_metadata(&target) {
                if metadata.file_type().is_symlink() || !metadata.is_file() {
                    return Err(TransactionError::Invalid);
                }
                #[cfg(unix)]
                if std::os::unix::fs::MetadataExt::nlink(&metadata) != 1 {
                    return Err(TransactionError::Invalid);
                }
                fs::remove_file(&target)?;
            }
            safe_parent(&target)?;
            fs::rename(&backup, &target)?;
        } else if let Ok(metadata) = fs::symlink_metadata(&target) {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(TransactionError::Invalid);
            }
            regular(&target)?;
            fs::remove_file(&target)?;
        }
        journal.operations.pop();
        write_journal(journal_path, journal)?;
    }
    fs::remove_dir_all(&backup_root).ok();
    if let Some(parent) = backup_root.parent() {
        let _ = fs::remove_dir(parent);
    }
    let fallback = journal_backup_path(journal_path);
    if object_exists(&fallback)? {
        fs::remove_file(&fallback)?;
    }
    fs::remove_file(journal_path)?;
    let _ = fs::remove_file(journal_path.with_extension("json.tmp"));
    let _ = sync_parent(journal_path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn remove_operations_omit_backup_and_legacy_null_is_accepted() {
        let operation = Operation {
            kind: "remove".into(),
            target: "data.win".into(),
            backup: None,
            state: "applied".into(),
        };
        let encoded = serde_json::to_value(&operation).unwrap();
        assert!(encoded.get("backup").is_none());

        let missing = serde_json::json!({
            "type": "remove",
            "target": "data.win",
            "state": "applied"
        });
        assert!(serde_json::from_value::<Operation>(missing).is_ok());
        let explicit_null = serde_json::json!({
            "type": "remove",
            "target": "data.win",
            "backup": null,
            "state": "applied"
        });
        assert_eq!(
            serde_json::from_value::<Operation>(explicit_null)
                .unwrap()
                .backup,
            None
        );
    }

    #[test]
    fn transaction_ids_require_digits_on_both_sides() {
        let root = tempfile::tempdir().unwrap();
        let mut journal = Journal {
            schema_version: 1,
            transaction_id: "1-1".into(),
            state: "patching".into(),
            started_at: None,
            completed_at: None,
            operations: Vec::new(),
        };
        assert!(validate(&journal, root.path()).is_ok());
        for invalid in ["-", "1-", "-1", "1--1", "a-1", "1-a", "1_1"] {
            journal.transaction_id = invalid.into();
            assert!(
                matches!(
                    validate(&journal, root.path()),
                    Err(TransactionError::Invalid)
                ),
                "{invalid}"
            );
        }
    }

    #[test]
    fn journal_paths_reject_encoded_and_backslash_traversal() {
        let root = tempfile::tempdir().unwrap();
        let mut journal = Journal {
            schema_version: 1,
            transaction_id: "1-1".into(),
            state: "patching".into(),
            started_at: None,
            completed_at: None,
            operations: Vec::new(),
        };
        for target in [
            "../outside",
            r"data\..\outside",
            "%252e%252e%252foutside",
            "/absolute",
            r"\\device",
            "C:drive-relative",
            ".",
        ] {
            journal.operations = vec![Operation {
                kind: "remove".into(),
                target: target.into(),
                backup: None,
                state: "applied".into(),
            }];
            assert!(
                matches!(
                    validate(&journal, root.path()),
                    Err(TransactionError::Invalid)
                ),
                "{target}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn deep_target_and_backup_reject_symlinked_ancestors_that_escape() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        let outside = root.path().join("outside");
        fs::create_dir_all(game.join("data")).unwrap();
        fs::create_dir_all(outside.join("nested")).unwrap();
        std::os::unix::fs::symlink(&outside, game.join("linked")).unwrap();

        let journal = Journal {
            schema_version: 1,
            transaction_id: "1-1".into(),
            state: "patching".into(),
            started_at: None,
            completed_at: None,
            operations: vec![Operation {
                kind: "restore".into(),
                target: "linked/nested/target.txt".into(),
                backup: Some("linked/nested/target.txt".into()),
                state: "pending".into(),
            }],
        };
        assert!(matches!(
            validate(&journal, &game),
            Err(TransactionError::Invalid)
        ));

        let backup_root = game.join(".deltamod-community-patch-backups").join("1-1");
        fs::create_dir_all(&backup_root).unwrap();
        std::os::unix::fs::symlink(&outside, backup_root.join("linked")).unwrap();
        let backup_escape = Journal {
            operations: vec![Operation {
                kind: "restore".into(),
                target: "data/target.txt".into(),
                backup: Some("linked/nested/target.txt".into()),
                state: "pending".into(),
            }],
            ..journal
        };
        assert!(matches!(
            validate(&backup_escape, &game),
            Err(TransactionError::Invalid)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn deep_target_allows_symlinked_ancestor_that_stays_inside_the_game() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        fs::create_dir_all(game.join("real/nested")).unwrap();
        std::os::unix::fs::symlink(game.join("real"), game.join("linked")).unwrap();
        let journal = Journal {
            schema_version: 1,
            transaction_id: "1-1".into(),
            state: "patching".into(),
            started_at: None,
            completed_at: None,
            operations: vec![Operation {
                kind: "restore".into(),
                target: "linked/nested/target.txt".into(),
                backup: Some("linked/nested/target.txt".into()),
                state: "pending".into(),
            }],
        };
        assert!(validate(&journal, &game).is_ok());
    }

    #[test]
    fn backup_records_normalized_relative_paths() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        fs::create_dir_all(game.join("data")).unwrap();
        fs::write(game.join("data/target.txt"), b"original").unwrap();
        let journal_path = game.join(".deltamod-community-patch-journal.json");
        let mut journal = Journal {
            schema_version: 1,
            transaction_id: "1-1".into(),
            state: "patching".into(),
            started_at: None,
            completed_at: None,
            operations: Vec::new(),
        };

        backup(&game, &journal_path, &mut journal, "data%2ftarget.txt").unwrap();

        assert_eq!(journal.operations.len(), 1);
        assert_eq!(journal.operations[0].target, "data/target.txt");
        assert_eq!(
            journal.operations[0].backup.as_deref(),
            Some("data/target.txt")
        );
        assert!(!game.join("data/target.txt").exists());
        let backup_root = game.join(".deltamod-community-patch-backups").join("1-1");
        assert_eq!(
            fs::read(backup_root.join("data/target.txt")).unwrap(),
            b"original"
        );
        assert!(!game.join("data%2ftarget.txt").exists());

        restore(&game, &journal_path, &mut journal).unwrap();
        assert_eq!(fs::read(game.join("data/target.txt")).unwrap(), b"original");
    }

    #[test]
    fn absent_journal_timestamps_are_omitted_and_legacy_null_is_accepted() {
        let journal = Journal {
            schema_version: 1,
            transaction_id: "1-1".into(),
            state: "patching".into(),
            started_at: None,
            completed_at: None,
            operations: Vec::new(),
        };
        let encoded = serde_json::to_value(&journal).unwrap();
        assert!(encoded.get("startedAt").is_none());
        assert!(encoded.get("completedAt").is_none());

        let explicit_null = serde_json::json!({
            "schemaVersion": 1,
            "transactionId": "1-1",
            "state": "patching",
            "startedAt": null,
            "completedAt": null,
            "operations": []
        });
        assert!(serde_json::from_value::<Journal>(explicit_null).is_ok());
    }

    #[test]
    fn backup_creates_missing_target_parents_for_new_files() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        fs::create_dir_all(&game).unwrap();
        let journal_path = game.join(".deltamod-community-patch-journal.json");
        let mut journal = Journal {
            schema_version: 1,
            transaction_id: "1-1".into(),
            state: "patching".into(),
            started_at: None,
            completed_at: None,
            operations: Vec::new(),
        };

        backup(
            &game,
            &journal_path,
            &mut journal,
            "data/nested/created.txt",
        )
        .unwrap();

        assert!(game.join("data/nested").is_dir());
        assert_eq!(journal.operations.len(), 1);
        assert_eq!(journal.operations[0].kind, "remove");
        assert_eq!(journal.operations[0].target, "data/nested/created.txt");
    }

    #[cfg(unix)]
    #[test]
    fn backup_parent_creation_rejects_symlink_escape_before_creating_directories() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        let outside = root.path().join("outside");
        fs::create_dir_all(&game).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, game.join("linked")).unwrap();
        let journal_path = game.join(".deltamod-community-patch-journal.json");
        let mut journal = Journal {
            schema_version: 1,
            transaction_id: "1-1".into(),
            state: "patching".into(),
            started_at: None,
            completed_at: None,
            operations: Vec::new(),
        };

        assert!(matches!(
            backup(
                &game,
                &journal_path,
                &mut journal,
                "linked/newdir/created.txt",
            ),
            Err(TransactionError::Invalid)
        ));
        assert!(!outside.join("newdir").exists());
        assert!(journal.operations.is_empty());
    }

    #[test]
    fn restore_removes_the_empty_backup_parent() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        fs::create_dir_all(&game).unwrap();
        fs::write(game.join("data.win"), b"original").unwrap();
        let journal_path = game.join(".deltamod-community-patch-journal.json");
        let mut journal = Journal {
            schema_version: 1,
            transaction_id: "1-1".into(),
            state: "patching".into(),
            started_at: None,
            completed_at: None,
            operations: Vec::new(),
        };

        backup(&game, &journal_path, &mut journal, "data.win").unwrap();
        restore(&game, &journal_path, &mut journal).unwrap();

        assert!(!game.join(".deltamod-community-patch-backups").exists());
    }

    #[test]
    fn missing_primary_recovers_from_backup_and_restores() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path();
        let journal_path = game.join(".deltamod-community-patch-journal.json");
        let backup_root = game.join(".deltamod-community-patch-backups").join("1-1");
        fs::create_dir_all(&backup_root).unwrap();
        fs::write(game.join("data.win"), b"patched").unwrap();
        fs::write(backup_root.join("data.win"), b"original").unwrap();

        let journal = Journal {
            schema_version: 1,
            transaction_id: "1-1".into(),
            state: "patched".into(),
            started_at: None,
            completed_at: None,
            operations: vec![Operation {
                kind: "restore".into(),
                target: "data.win".into(),
                backup: Some("data.win".into()),
                state: "applied".into(),
            }],
        };
        write_journal(&journal_path, &journal).unwrap();

        let fallback = journal_backup_path(&journal_path);
        fs::rename(&journal_path, &fallback).unwrap();
        assert!(!journal_path.exists());
        assert!(fallback.exists());

        let mut recovered = load_journal(&journal_path).unwrap().unwrap();
        assert!(journal_path.exists());
        assert!(!fallback.exists());
        restore(game, &journal_path, &mut recovered).unwrap();

        assert_eq!(fs::read(game.join("data.win")).unwrap(), b"original");
        assert!(!journal_path.exists());
        assert!(!journal_backup_path(&journal_path).exists());
    }

    #[cfg(unix)]
    #[test]
    fn pending_linked_backup_is_invalid_not_missing() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path();
        let journal_path = game.join(".deltamod-community-patch-journal.json");
        let backup_root = game.join(".deltamod-community-patch-backups").join("1-1");
        fs::create_dir_all(&backup_root).unwrap();
        std::os::unix::fs::symlink(game.join("missing-target"), backup_root.join("data.win"))
            .unwrap();

        let mut journal = Journal {
            schema_version: 1,
            transaction_id: "1-1".into(),
            state: "patching".into(),
            started_at: None,
            completed_at: None,
            operations: vec![Operation {
                kind: "restore".into(),
                target: "data.win".into(),
                backup: Some("data.win".into()),
                state: "pending".into(),
            }],
        };

        let error = restore(game, &journal_path, &mut journal).unwrap_err();
        assert!(matches!(error, TransactionError::Invalid));
        assert_eq!(journal.operations.len(), 1);
        assert!(fs::symlink_metadata(backup_root.join("data.win"))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn linked_journal_files_are_not_promoted_or_replaced_during_write() {
        let root = tempfile::tempdir().unwrap();
        let journal_path = root.path().join(".deltamod-community-patch-journal.json");
        let backup = journal_backup_path(&journal_path);
        let outside = root.path().join("outside.json");
        fs::write(&outside, b"outside").unwrap();
        let journal = Journal {
            schema_version: 1,
            transaction_id: "1-1".into(),
            state: "patching".into(),
            started_at: None,
            completed_at: None,
            operations: Vec::new(),
        };

        std::os::unix::fs::symlink(&outside, &backup).unwrap();
        assert!(matches!(
            write_journal(&journal_path, &journal),
            Err(TransactionError::Invalid)
        ));
        assert!(fs::symlink_metadata(&backup)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!journal_path.exists());
        assert_eq!(fs::read(&outside).unwrap(), b"outside");
        fs::remove_file(&backup).unwrap();
        fs::remove_file(journal_path.with_extension("json.tmp")).unwrap();

        std::os::unix::fs::symlink(&outside, &journal_path).unwrap();
        assert!(matches!(
            write_journal(&journal_path, &journal),
            Err(TransactionError::Invalid)
        ));
        assert!(fs::symlink_metadata(&journal_path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&outside).unwrap(), b"outside");
    }

    #[test]
    fn preexisting_journal_temporary_is_not_overwritten() {
        let root = tempfile::tempdir().unwrap();
        let journal_path = root.path().join(".deltamod-community-patch-journal.json");
        let temporary = journal_path.with_extension("json.tmp");
        fs::write(&temporary, b"do not replace").unwrap();
        let journal = Journal {
            schema_version: 1,
            transaction_id: "1-1".into(),
            state: "patching".into(),
            started_at: None,
            completed_at: None,
            operations: Vec::new(),
        };

        assert!(write_journal(&journal_path, &journal).is_err());
        assert_eq!(fs::read(&temporary).unwrap(), b"do not replace");
        assert!(!journal_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn hardlinked_primary_journal_is_invalid() {
        let root = tempfile::tempdir().unwrap();
        let journal_path = root.path().join(".deltamod-community-patch-journal.json");
        let journal = Journal {
            schema_version: 1,
            transaction_id: "1-1".into(),
            state: "patching".into(),
            started_at: None,
            completed_at: None,
            operations: Vec::new(),
        };
        write_journal(&journal_path, &journal).unwrap();
        assert!(load_journal(&journal_path).unwrap().is_some());

        let shared = root.path().join("shared-journal.json");
        fs::rename(&journal_path, &shared).unwrap();
        fs::hard_link(&shared, &journal_path).unwrap();
        let error = load_journal(&journal_path).unwrap_err();
        assert!(matches!(error, TransactionError::Invalid));
    }

    #[cfg(unix)]
    #[test]
    fn hardlinked_backup_journal_is_invalid_not_promoted() {
        let root = tempfile::tempdir().unwrap();
        let journal_path = root.path().join(".deltamod-community-patch-journal.json");
        let backup = journal_backup_path(&journal_path);
        let journal = Journal {
            schema_version: 1,
            transaction_id: "1-1".into(),
            state: "patching".into(),
            started_at: None,
            completed_at: None,
            operations: Vec::new(),
        };
        write_journal(&journal_path, &journal).unwrap();

        let shared = root.path().join("shared-journal.json");
        fs::rename(&journal_path, &shared).unwrap();
        fs::hard_link(&shared, &backup).unwrap();
        let error = load_journal(&journal_path).unwrap_err();
        assert!(matches!(error, TransactionError::Invalid));
        assert!(!journal_path.exists());
        assert_eq!(fs::metadata(&backup).unwrap().nlink(), 2);
        assert!(shared.exists());
    }

    #[cfg(unix)]
    #[test]
    fn linked_primary_journal_is_invalid_not_missing() {
        let root = tempfile::tempdir().unwrap();
        let journal_path = root.path().join(".deltamod-community-patch-journal.json");
        std::os::unix::fs::symlink(root.path().join("missing-journal"), &journal_path).unwrap();

        let error = load_journal(&journal_path).unwrap_err();
        assert!(matches!(error, TransactionError::Invalid));
    }
}
