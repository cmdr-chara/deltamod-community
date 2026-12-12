use super::{ImportError, Manifest};
use deltamod_tools_runtime::{read_relative_regular_file, SecurePathError};
use std::io::{self, Write};
use std::path::Path;

fn rename_wrapper_icon(root: &Path) -> Result<(), ImportError> {
    deltamod_tools_runtime::rename_owned_entry(root, Path::new("_icon.png"), Path::new("icon.png"))
        .map_err(|error| ImportError::Io(io::Error::other(error)))
}

fn is_not_found(error: &SecurePathError) -> bool {
    matches!(
        error,
        SecurePathError::Io(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

pub(super) fn read_optional_manifest_file(
    root: &Path,
    name: &str,
    max_bytes: u64,
    unsafe_message: &'static str,
    size_message: &'static str,
) -> Result<Option<Vec<u8>>, ImportError> {
    match read_relative_regular_file(root, Path::new(name), max_bytes) {
        Ok(bytes) if bytes.is_empty() => Err(ImportError::Manifest(size_message)),
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if is_not_found(&error) => Ok(None),
        Err(SecurePathError::TooLarge) => Err(ImportError::Manifest(size_message)),
        Err(_) => Err(ImportError::Manifest(unsafe_message)),
    }
}

pub(crate) fn json_to_toml(value: serde_json::Value) -> Result<toml::Value, ImportError> {
    match value {
        serde_json::Value::Null => Err(ImportError::Manifest("legacy JSON contains null")),
        serde_json::Value::Bool(value) => Ok(toml::Value::Boolean(value)),
        serde_json::Value::Number(value) => {
            if let Some(value) = value.as_i64() {
                Ok(toml::Value::Integer(value))
            } else if let Some(value) = value.as_u64() {
                i64::try_from(value)
                    .map(toml::Value::Integer)
                    .map_err(|_| ImportError::Manifest("legacy JSON integer is out of range"))
            } else {
                value
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .map(toml::Value::Float)
                    .ok_or(ImportError::Manifest(
                        "legacy JSON contains an invalid number",
                    ))
            }
        }
        serde_json::Value::String(value) => Ok(toml::Value::String(value)),
        serde_json::Value::Array(values) => values
            .into_iter()
            .map(json_to_toml)
            .collect::<Result<Vec<_>, _>>()
            .map(toml::Value::Array),
        serde_json::Value::Object(values) => values
            .into_iter()
            .map(|(key, value)| Ok((key, json_to_toml(value)?)))
            .collect::<Result<toml::map::Map<_, _>, ImportError>>()
            .map(toml::Value::Table),
    }
}

pub(super) fn normalize_legacy_manifest(root: &Path, max_bytes: u64) -> Result<(), ImportError> {
    let icon_path = root.join("icon.png");
    let wrapper_icon_path = root.join("_icon.png");
    let toml_path = root.join("meta.toml");
    // A canonical TOML manifest is authoritative. Leave any legacy JSON in
    // place so a package cannot accidentally have its identity replaced by a
    // stale sidecar.
    let canonical_manifest = read_optional_manifest_file(
        root,
        "meta.toml",
        max_bytes,
        "meta.toml could not be read safely",
        "meta.toml has an invalid size",
    )?;
    if canonical_manifest.is_some() {
        if !icon_path.exists() && wrapper_icon_path.exists() {
            rename_wrapper_icon(root)?;
        }
        return Ok(());
    }
    let legacy_json = read_optional_manifest_file(
        root,
        "meta.json",
        max_bytes,
        "legacy meta.json could not be read safely",
        "legacy meta.json has an invalid size",
    )?;
    let (source_name, bytes) = if let Some(bytes) = legacy_json {
        ("meta.json", bytes)
    } else if let Some(bytes) = read_optional_manifest_file(
        root,
        "_deltamodInfo.json",
        max_bytes,
        "legacy meta.json could not be read safely",
        "legacy meta.json has an invalid size",
    )? {
        ("_deltamodInfo.json", bytes)
    } else {
        return Ok(());
    };
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| ImportError::Manifest("legacy meta.json is not UTF-8"))?;
    let mut value = serde_json::from_str::<serde_json::Value>(text)
        .map_err(|_| ImportError::Manifest("legacy meta.json is invalid"))?;
    let color = if let Some(metadata) = value
        .get_mut("metadata")
        .and_then(serde_json::Value::as_object_mut)
    {
        let color = metadata.remove("color");
        if let Some(demo_mod) = metadata.remove("demoMod") {
            let demo_mod = demo_mod.as_bool().ok_or(ImportError::Manifest(
                "legacy metadata.demoMod must be boolean",
            ))?;
            if !metadata.contains_key("game") {
                metadata.insert(
                    "game".to_owned(),
                    serde_json::Value::String(if demo_mod {
                        "toby.deltarune.demo".to_owned()
                    } else {
                        "toby.deltarune".to_owned()
                    }),
                );
            }
        }
        color
    } else {
        None
    };
    if let (Some(color), Some(root)) = (color, value.as_object_mut()) {
        root.insert("color".to_owned(), color);
    }
    let toml = toml::to_string_pretty(&json_to_toml(value)?)
        .map_err(|_| ImportError::Manifest("legacy meta.json could not be converted"))?;
    if toml.len() as u64 > max_bytes {
        return Err(ImportError::Manifest("converted meta.toml is too large"));
    }
    // Keep conversion private and all-or-nothing. The temporary file is
    // removed by NamedTempFile on every error; persist_noclobber then gives
    // the canonical name without ever truncating an existing manifest.
    let mut output = tempfile::NamedTempFile::new_in(root)?;
    output.write_all(toml.as_bytes())?;
    output.as_file().sync_all()?;
    output
        .persist_noclobber(&toml_path)
        .map_err(|error| error.error)?;
    deltamod_tools_runtime::remove_owned_file(root, Path::new(source_name))
        .map_err(|error| ImportError::Io(io::Error::other(error)))?;
    if !icon_path.exists() && wrapper_icon_path.exists() {
        rename_wrapper_icon(root)?;
    }
    Ok(())
}

pub(super) fn read_manifest(root: &Path, max_bytes: u64) -> Result<Manifest, ImportError> {
    let canonical = read_optional_manifest_file(
        root,
        "meta.toml",
        max_bytes,
        "meta.toml could not be read safely",
        "meta.toml has an invalid size",
    )?;
    let value = if let Some(bytes) = canonical {
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| ImportError::Manifest("meta.toml is not UTF-8"))?;
        toml::from_str::<toml::Value>(text)
            .map_err(|_| ImportError::Manifest("meta.toml is invalid"))?
    } else {
        let legacy_json = read_optional_manifest_file(
            root,
            "meta.json",
            max_bytes,
            "legacy meta.json could not be read safely",
            "legacy meta.json has an invalid size",
        )?;
        let legacy = if let Some(bytes) = legacy_json {
            Some(bytes)
        } else {
            read_optional_manifest_file(
                root,
                "_deltamodInfo.json",
                max_bytes,
                "legacy meta.json could not be read safely",
                "legacy meta.json has an invalid size",
            )?
        };
        let Some(bytes) = legacy else {
            return Err(ImportError::Manifest("root meta.toml is missing"));
        };
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| ImportError::Manifest("legacy meta.json is not UTF-8"))?;
        json_to_toml(
            serde_json::from_str::<serde_json::Value>(text)
                .map_err(|_| ImportError::Manifest("legacy meta.json is invalid"))?,
        )?
    };
    let metadata = value
        .get("metadata")
        .and_then(toml::Value::as_table)
        .ok_or(ImportError::Manifest("metadata table is missing"))?;
    let package_id = metadata
        .get("packageID")
        .and_then(toml::Value::as_str)
        .ok_or(ImportError::Manifest("metadata.packageID is missing"))?;
    if package_id == "und.und.und"
        || package_id.is_empty()
        || package_id.len() > 128
        || !package_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        || package_id.starts_with('.')
        || package_id.ends_with('.')
    {
        return Err(ImportError::Manifest("metadata.packageID is unsafe"));
    }
    if !metadata.contains_key("game") && !metadata.contains_key("demoMod") {
        return Err(ImportError::Manifest("metadata.game is missing"));
    }
    Ok(Manifest {
        package_id: package_id.into(),
        version: metadata
            .get("version")
            .and_then(toml::Value::as_str)
            .map(str::to_owned),
    })
}
