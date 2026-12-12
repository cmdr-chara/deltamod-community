use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use thiserror::Error;

mod paths;

use paths::*;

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

/// Remove one validated leaf through its pinned parent without following links.
/// Hardlinked or substituted victims fail closed instead of being unlinked.
fn remove_owned_leaf(path: &Path) -> Result<(), TransactionError> {
    let parent = path.parent().ok_or(TransactionError::Invalid)?;
    let name = path.file_name().ok_or(TransactionError::Invalid)?;
    deltamod_tools_runtime::remove_owned_file(parent, Path::new(name))
        .map_err(|error| TransactionError::Io(io::Error::other(error.to_string())))
}

pub fn load_journal(path: &Path) -> Result<Option<Journal>, TransactionError> {
    let backup = journal_backup_path(path);
    if !object_exists(path)? {
        if !object_exists(&backup)? {
            return Ok(None);
        }
        journal_path_snapshot(&backup)?;
        rename_noreplace_same_parent(&backup, path)?;
        sync_parent(path)?;
    }
    let journal = read_journal_file(path)?;
    if object_exists(&backup)? {
        let _ = remove_owned_leaf(&backup);
        let _ = sync_parent(path);
    }
    Ok(Some(journal))
}

pub fn write_journal(path: &Path, journal: &Journal) -> Result<(), TransactionError> {
    let mut bytes = serde_json::to_vec_pretty(journal).map_err(|_| TransactionError::Invalid)?;
    bytes.push(b'\n');
    let parent = path.parent().ok_or(TransactionError::Invalid)?;
    fs::create_dir_all(parent)?;
    let temp = path.with_extension("json.tmp");
    let backup = journal_backup_path(path);

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    file.write_all(&bytes)?;
    file.flush()?;
    file.sync_all()?;
    drop(file);

    if !object_exists(path)? && object_exists(&backup)? {
        journal_path_snapshot(&backup)?;
        rename_noreplace_same_parent(&backup, path)?;
        sync_parent(path)?;
    }

    if !object_exists(path)? {
        rename_noreplace_same_parent(&temp, path)?;
        if let Err(error) = sync_parent(path) {
            let _ = remove_owned_leaf(path);
            let _ = remove_owned_leaf(&temp);
            return Err(error);
        }
        return Ok(());
    }

    if object_exists(&backup)? {
        remove_owned_leaf(&backup)?;
    }
    journal_path_snapshot(path)?;
    rename_noreplace_same_parent(path, &backup)?;
    if let Err(error) = sync_parent(path) {
        let _ = rename_noreplace_same_parent(&backup, path);
        let _ = remove_owned_leaf(&temp);
        return Err(error);
    }
    if let Err(error) = rename_noreplace_same_parent(&temp, path) {
        let _ = rename_noreplace_same_parent(&backup, path);
        let _ = remove_owned_leaf(&temp);
        return Err(error);
    }

    // Once the new primary exists, an fsync failure is no longer a failed
    // transaction: the synced backup remains a recoverable fallback.
    if sync_parent(path).is_ok() {
        let _ = remove_owned_leaf(&backup);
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
        rename_noreplace_in_root(game_root, &target, &backup)?;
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
                remove_owned_leaf(&target)?;
            }
            safe_parent(&target)?;
            rename_noreplace_in_root(game_root, &backup, &target)?;
        } else if let Ok(metadata) = fs::symlink_metadata(&target) {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(TransactionError::Invalid);
            }
            regular(&target)?;
            remove_owned_leaf(&target)?;
        }
        journal.operations.pop();
        write_journal(journal_path, journal)?;
    }
    let backup_root_relative =
        Path::new(".deltamod-community-patch-backups").join(&journal.transaction_id);
    // Root-anchored owned removal: a backup tree swapped in during restore
    // fails closed instead of redirecting the recursive cleanup.
    let _ = deltamod_tools_runtime::remove_owned_tree(game_root, &backup_root_relative);
    if let Some(parent) = backup_root.parent() {
        let _ = fs::remove_dir(parent);
    }
    let fallback = journal_backup_path(journal_path);
    if object_exists(&fallback)? {
        remove_owned_leaf(&fallback)?;
    }
    remove_owned_leaf(journal_path)?;
    let _ = remove_owned_leaf(&journal_path.with_extension("json.tmp"));
    let _ = sync_parent(journal_path);
    Ok(())
}

#[cfg(test)]
mod tests;
