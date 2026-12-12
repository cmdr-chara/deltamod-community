use super::*;

fn valid_commit_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 160
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

fn valid_commit_destination_name(value: &str) -> bool {
    valid_commit_component(value)
        && value != "und.und.und"
        && !value.starts_with('.')
        && !value.ends_with('.')
        && value.len() <= 128
}

fn valid_commit_source_name(value: &str) -> bool {
    valid_commit_component(value)
        && (value.starts_with(".mod-import-") || value.starts_with(".mod-commit-"))
}

fn valid_commit_backup_name(value: &str) -> bool {
    valid_commit_component(value) && value.starts_with(".mod-backup-")
}

fn commit_journal_name(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    (name.starts_with(COMMIT_JOURNAL_PREFIX) && name.ends_with(".json")).then(|| name.to_owned())
}

fn read_commit_journal(
    path: &Path,
    root: &Path,
) -> Result<Option<(String, String, String)>, ImportError> {
    let Some(journal_name) = commit_journal_name(path) else {
        return Ok(None);
    };
    let bytes = deltamod_tools_runtime::read_relative_regular_file(
        root,
        Path::new(&journal_name),
        MAX_COMMIT_JOURNAL_BYTES,
    )
    .map_err(|_| ImportError::Destination("mod replacement journal is unsafe"))?;
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|_| ImportError::Destination("mod replacement journal is invalid"))?;
    if value
        .get("schemaVersion")
        .and_then(serde_json::Value::as_u64)
        != Some(1)
    {
        return Err(ImportError::Destination(
            "mod replacement journal is invalid",
        ));
    }
    let destination = value
        .get("destination")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let backup = value
        .get("backup")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let source = value
        .get("source")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if !valid_commit_destination_name(destination)
        || !valid_commit_backup_name(backup)
        || !valid_commit_source_name(source)
    {
        return Err(ImportError::Destination(
            "mod replacement journal is invalid",
        ));
    }
    Ok(Some((
        destination.to_owned(),
        backup.to_owned(),
        source.to_owned(),
    )))
}

fn remove_owned_commit_tree(path: &Path) -> Result<(), ImportError> {
    let Some(parent) = path.parent() else {
        return Err(ImportError::Destination(
            "mod replacement cleanup path is invalid",
        ));
    };
    let Some(name) = path.file_name() else {
        return Err(ImportError::Destination(
            "mod replacement cleanup path is invalid",
        ));
    };
    deltamod_tools_runtime::remove_owned_tree(parent, Path::new(name))
        .map_err(|error| ImportError::Io(io::Error::other(error)))
}

fn remove_owned_commit_journal(path: &Path) -> Result<(), ImportError> {
    let Some(parent) = path.parent() else {
        return Err(ImportError::Destination(
            "mod replacement journal path is invalid",
        ));
    };
    let Some(name) = path.file_name() else {
        return Err(ImportError::Destination(
            "mod replacement journal path is invalid",
        ));
    };
    deltamod_tools_runtime::remove_owned_file(parent, Path::new(name))
        .map_err(|error| ImportError::Io(io::Error::other(error)))
}

fn lstat_or_none(path: &Path) -> Result<Option<fs::Metadata>, ImportError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn remove_generated_commit_dir(path: &Path) -> Result<(), ImportError> {
    let Some(metadata) = lstat_or_none(path)? else {
        return Ok(());
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(ImportError::Destination(
            "mod replacement staging path is unsafe",
        ));
    }
    remove_owned_commit_tree(path)
}

fn rename_commit_tree(source: &Path, destination: &Path) -> Result<(), ImportError> {
    let parent = destination
        .parent()
        .ok_or(ImportError::Destination("destination has no parent"))?;
    if source.parent() != Some(parent) {
        return Err(ImportError::Destination(
            "mod replacement source escaped the commit root",
        ));
    }
    let source_name = source.file_name().ok_or(ImportError::Destination(
        "mod replacement source name is invalid",
    ))?;
    let destination_name = destination.file_name().ok_or(ImportError::Destination(
        "mod replacement destination name is invalid",
    ))?;
    deltamod_tools_runtime::rename_owned_tree(
        parent,
        Path::new(source_name),
        Path::new(destination_name),
    )
    .map_err(|error| ImportError::Io(io::Error::other(error)))
}

fn recover_commit_journal(root: &Path, journal_path: &Path) -> Result<bool, ImportError> {
    let Some((destination_name, backup_name, source_name)) =
        read_commit_journal(journal_path, root)?
    else {
        return Ok(false);
    };
    let destination = root.join(&destination_name);
    let backup = root.join(&backup_name);
    let source = root.join(&source_name);
    let destination_state = lstat_or_none(&destination)?;
    let backup_state = lstat_or_none(&backup)?;
    let source_state = lstat_or_none(&source)?;

    match (destination_state, backup_state) {
        (Some(_), None) => {
            // The original was not moved, or publication plus backup cleanup
            // already completed. In both states the visible destination is the
            // commit result that must remain in place.
            remove_generated_commit_dir(&source)?;
        }
        (None, Some(metadata)) => {
            // The original was moved aside but the replacement was not
            // published. Restore the original before removing the intent.
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(ImportError::Destination("mod replacement backup is unsafe"));
            }
            rename_commit_tree(&backup, &destination)?;
            remove_generated_commit_dir(&source)?;
        }
        (Some(_), Some(metadata)) => {
            // A missing source means publication renamed it into place before
            // the crash. If the source still exists, publication could not have
            // completed and the visible destination may be a foreign collision;
            // leave every tree and the journal untouched instead of discarding
            // the rollback copy.
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(ImportError::Destination("mod replacement backup is unsafe"));
            }
            if source_state.is_some() {
                return Err(ImportError::Destination(
                    "mod replacement destination conflicts with recovery",
                ));
            }
            remove_generated_commit_dir(&backup)?;
            remove_generated_commit_dir(&source)?;
        }
        (None, None) => {
            return Err(ImportError::Destination(
                "mod replacement journal has no recoverable tree",
            ));
        }
    }
    remove_owned_commit_journal(journal_path)?;
    Ok(true)
}

/// Recovers interrupted replacement commits in a packet root. Invalid or
/// inconsistent journals are left untouched instead of guessing which tree is
/// authoritative.
pub fn recover_interrupted_mod_commits(packet_root: &Path) -> Result<usize, ImportError> {
    let metadata = fs::symlink_metadata(packet_root).map_err(|_| ImportError::InvalidSource)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(ImportError::InvalidSource);
    }
    let mut recovered = 0;
    for entry in fs::read_dir(packet_root)? {
        let entry = entry?;
        let path = entry.path();
        if commit_journal_name(&path).is_none() {
            continue;
        }
        if recover_commit_journal(packet_root, &path).unwrap_or(false) {
            recovered += 1;
        }
    }
    Ok(recovered)
}

fn write_commit_journal(
    parent: &Path,
    source: &Path,
    destination: &Path,
    backup: &Path,
) -> Result<PathBuf, ImportError> {
    let source_name = source
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| valid_commit_source_name(value))
        .ok_or(ImportError::Destination(
            "mod replacement source name is invalid",
        ))?;
    let destination_name = destination
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| valid_commit_destination_name(value))
        .ok_or(ImportError::Destination(
            "mod replacement destination name is invalid",
        ))?;
    let backup_name = backup
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| valid_commit_backup_name(value))
        .ok_or(ImportError::Destination(
            "mod replacement backup name is invalid",
        ))?;
    let journal = parent.join(format!(
        "{COMMIT_JOURNAL_PREFIX}{}.json",
        uuid::Uuid::new_v4()
    ));
    deltamod_storage_domain::atomic_write_json(
        &journal,
        &serde_json::json!({
            "schemaVersion": 1,
            "destination": destination_name,
            "backup": backup_name,
            "source": source_name,
        }),
        false,
    )
    .map_err(|_| ImportError::Destination("mod replacement journal is unsafe"))?;
    Ok(journal)
}

pub(super) fn commit(
    source: PathBuf,
    destination: &Path,
    replacing: bool,
) -> Result<(), ImportError> {
    commit_with_cleanup(source, destination, replacing, |path| {
        remove_owned_commit_tree(path).map_err(|error| match error {
            ImportError::Io(error) => error,
            _ => io::Error::other("mod replacement backup cleanup is unsafe"),
        })
    })
}

pub(super) fn commit_with_cleanup<F>(
    source: PathBuf,
    destination: &Path,
    replacing: bool,
    cleanup_backup: F,
) -> Result<(), ImportError>
where
    F: FnOnce(&Path) -> io::Result<()>,
{
    // The recovery state machine assumes replacement commits cannot interleave
    // inside the application. Keep only the rename critical section serialized.
    let _commit_guard = COMMIT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !replacing {
        return rename_commit_tree(&source, destination);
    }
    let parent = destination
        .parent()
        .ok_or(ImportError::Destination("destination has no parent"))?;
    let backup = Builder::new().prefix(".mod-backup-").tempdir_in(parent)?;
    fs::remove_dir(backup.path())?;
    let backup_path = backup.keep();
    let journal = write_commit_journal(parent, &source, destination, &backup_path)?;
    if let Err(error) = rename_commit_tree(destination, &backup_path) {
        let _ = remove_owned_commit_journal(&journal);
        return Err(error);
    }
    if let Err(error) = rename_commit_tree(&source, destination) {
        if rename_commit_tree(&backup_path, destination).is_ok() {
            let _ = remove_owned_commit_tree(&source);
            let _ = remove_owned_commit_journal(&journal);
        }
        return Err(error);
    }

    // Publication already succeeded. Backup cleanup is best-effort so a
    // cleanup failure cannot be reported as an installation failure. Retain
    // the journal in that case so startup recovery can finish the cleanup.
    if cleanup_backup(&backup_path).is_ok() {
        let _ = remove_owned_commit_journal(&journal);
    }
    Ok(())
}
