use super::{ImportError, Manifest};
use std::fs;
use std::io::Write;
use std::path::Path;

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
    let json_path = root.join("meta.json");
    let wrapper_path = root.join("_deltamodInfo.json");
    let icon_path = root.join("icon.png");
    let wrapper_icon_path = root.join("_icon.png");
    let toml_path = root.join("meta.toml");
    // A canonical TOML manifest is authoritative. Leave any legacy JSON in
    // place so a package cannot accidentally have its identity replaced by a
    // stale sidecar.
    if toml_path.exists() {
        if !icon_path.exists() && wrapper_icon_path.exists() {
            fs::rename(wrapper_icon_path, icon_path)?;
        }
        return Ok(());
    }
    let source_path = if json_path.exists() {
        json_path.clone()
    } else if wrapper_path.exists() {
        wrapper_path
    } else {
        return Ok(());
    };
    let metadata = fs::metadata(&source_path)
        .map_err(|_| ImportError::Manifest("legacy meta.json is missing"))?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > max_bytes {
        return Err(ImportError::Manifest(
            "legacy meta.json has an invalid size",
        ));
    }
    let text = fs::read_to_string(&source_path)
        .map_err(|_| ImportError::Manifest("legacy meta.json is not UTF-8"))?;
    let mut value = serde_json::from_str::<serde_json::Value>(&text)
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
    fs::remove_file(source_path)?;
    if !icon_path.exists() && wrapper_icon_path.exists() {
        fs::rename(wrapper_icon_path, icon_path)?;
    }
    Ok(())
}

pub(super) fn read_manifest(root: &Path, max_bytes: u64) -> Result<Manifest, ImportError> {
    let toml_path = root.join("meta.toml");
    let json_path = root.join("meta.json");
    let legacy_path = root.join("_deltamodInfo.json");
    let value = if toml_path.exists() {
        let metadata = fs::metadata(&toml_path)
            .map_err(|_| ImportError::Manifest("root meta.toml is missing"))?;
        if !metadata.is_file() || metadata.len() == 0 || metadata.len() > max_bytes {
            return Err(ImportError::Manifest("meta.toml has an invalid size"));
        }
        let text = fs::read_to_string(&toml_path)
            .map_err(|_| ImportError::Manifest("meta.toml is not UTF-8"))?;
        toml::from_str::<toml::Value>(&text)
            .map_err(|_| ImportError::Manifest("meta.toml is invalid"))?
    } else {
        let path = if json_path.exists() {
            json_path
        } else {
            legacy_path
        };
        let metadata =
            fs::metadata(&path).map_err(|_| ImportError::Manifest("root meta.toml is missing"))?;
        if !metadata.is_file() || metadata.len() == 0 || metadata.len() > max_bytes {
            return Err(ImportError::Manifest(
                "legacy meta.json has an invalid size",
            ));
        }
        let text = fs::read_to_string(path)
            .map_err(|_| ImportError::Manifest("legacy meta.json is not UTF-8"))?;
        json_to_toml(
            serde_json::from_str::<serde_json::Value>(&text)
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
