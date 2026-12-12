use super::*;

pub(crate) fn rename_extracted_tree(
    root: &Path,
    source: &Path,
    destination: &Path,
) -> Result<(), ImportError> {
    let source_relative = source
        .strip_prefix(root)
        .map_err(|_| ImportError::Destination("archive commit source escaped its private root"))?;
    let destination_relative = destination
        .strip_prefix(root)
        .map_err(|_| ImportError::Destination("archive destination escaped its private root"))?;
    deltamod_tools_runtime::rename_owned_tree(root, source_relative, destination_relative)
        .map_err(|error| ImportError::Io(io::Error::other(error)))
}

pub(crate) fn canonical_destination(
    parent: &Path,
    destination: &Path,
) -> Result<PathBuf, ImportError> {
    let name = destination.file_name().ok_or(ImportError::Destination(
        "archive destination name is invalid",
    ))?;
    Ok(parent.join(name))
}

pub(crate) fn write_identity(root: &Path, destination: &Path) -> Result<(), ImportError> {
    let existing = destination.join("__deltaID.json");
    let existing_bytes = match fs::symlink_metadata(&existing) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => Some(
            deltamod_tools_runtime::read_relative_regular_file(
                destination,
                Path::new("__deltaID.json"),
                64 * 1024,
            )
            .map_err(|_| ImportError::Manifest("installed identity is unsafe"))?,
        ),
        Ok(_) => return Err(ImportError::Manifest("installed identity is unsafe")),
    };
    let identity = existing_bytes
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .filter(|value| {
            value
                .get("uniqueId")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|id| {
                    !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)
                })
        })
        .unwrap_or_else(|| {
            serde_json::json!({
                "uniqueId": uuid::Uuid::new_v4().to_string(),
                "new": true
            })
        });
    let bytes = serde_json::to_vec_pretty(&identity)
        .map_err(|_| ImportError::Manifest("mod identity could not be serialized"))?;
    fs::write(root.join("__deltaID.json"), bytes)?;
    Ok(())
}

pub(crate) fn write_source_metadata(
    root: &Path,
    max_bytes: u64,
    source: &LegacySourceMetadata,
) -> Result<(), ImportError> {
    let path = root.join("meta.toml");
    let bytes = crate::manifest::read_optional_manifest_file(
        root,
        "meta.toml",
        max_bytes,
        "meta.toml could not be read safely",
        "meta.toml has an invalid size",
    )?
    .ok_or(ImportError::Manifest("root meta.toml is missing"))?;
    let text =
        std::str::from_utf8(&bytes).map_err(|_| ImportError::Manifest("meta.toml is not UTF-8"))?;
    let mut value = toml::from_str::<toml::Value>(text)
        .map_err(|_| ImportError::Manifest("meta.toml is invalid"))?;
    let metadata = value
        .get_mut("metadata")
        .and_then(toml::Value::as_table_mut)
        .ok_or(ImportError::Manifest("metadata table is missing"))?;
    metadata.insert(
        "gamebanana_id".into(),
        toml::Value::String(source.gamebanana_id.clone()),
    );
    metadata.insert(
        "gamebanana_model".into(),
        toml::Value::String(source.gamebanana_model.clone()),
    );
    let serialized = toml::to_string(&value)
        .map_err(|_| ImportError::Manifest("meta.toml could not be serialized"))?;
    if serialized.len() as u64 > max_bytes {
        return Err(ImportError::Manifest("meta.toml has an invalid size"));
    }
    deltamod_storage_domain::atomic_write_bytes(&path, serialized.as_bytes(), false).map_err(
        |error| match error {
            deltamod_storage_domain::StorageError::Io(error) => ImportError::Io(error),
            _ => ImportError::Manifest("meta.toml could not be written safely"),
        },
    )?;
    Ok(())
}

pub(crate) fn validate_limits(limits: Limits) -> Result<(), ImportError> {
    if limits.max_entries == 0
        || limits.max_archive_bytes == 0
        || limits.max_entry_bytes == 0
        || limits.max_expanded_bytes == 0
        || limits.max_ratio == 0
        || limits.max_depth == 0
        || limits.max_manifest_bytes == 0
    {
        return Err(ImportError::Limit("limits must be non-zero"));
    }
    Ok(())
}

pub(crate) fn check_cancelled(cancelled: &impl Fn() -> bool) -> Result<(), ImportError> {
    if cancelled() {
        Err(ImportError::Cancelled)
    } else {
        Ok(())
    }
}

pub(crate) fn identify_content_root(staging: &Path) -> Result<PathBuf, ImportError> {
    identify_content_root_preserving(staging, |_| false)
}

pub(crate) fn identify_content_root_preserving<P: Fn(&str) -> bool>(
    staging: &Path,
    preserve: P,
) -> Result<PathBuf, ImportError> {
    let entries = fs::read_dir(staging)?.collect::<Result<Vec<_>, _>>()?;
    let content = entries
        .iter()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name != "__MACOSX" && name != ".DS_Store" && !name.starts_with("._")
        })
        .collect::<Vec<_>>();
    // Wrapper detection ignores Finder metadata only after the entire archive
    // was inventoried, size-bounded, extracted and link/path-validated. A lone
    // directory the caller still recognises as content is not a wrapper.
    if content.len() == 1 && content[0].file_type()?.is_dir() {
        let name = content[0].file_name();
        if preserve(&name.to_string_lossy()) {
            return Ok(staging.to_path_buf());
        }
        Ok(content[0].path())
    } else {
        Ok(staging.to_path_buf())
    }
}
