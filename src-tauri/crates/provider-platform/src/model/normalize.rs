use super::*;

#[allow(clippy::too_many_arguments)]
pub(crate) fn provider_ref(
    provider: KnownProvider,
    item_kind: ProviderItemKind,
    resource_id: &str,
    scope: Option<&str>,
    artifact_id: Option<&str>,
    artifact_kind: ProviderArtifactKind,
    version_id: Option<&str>,
    canonical_url: Option<String>,
) -> ProviderResult<ProviderRef> {
    if [Some(resource_id), scope, artifact_id, version_id]
        .into_iter()
        .flatten()
        .any(credential_shaped_identifier)
        || canonical_url.as_deref().is_some_and(credential_shaped_text)
    {
        return Err(ProviderFailure::invalid_payload(provider));
    }

    let resource_id = ProviderResourceId::parse(resource_id)
        .map_err(|_| ProviderFailure::invalid_payload(provider))?;
    let scope = scope
        .map(ProviderScope::parse)
        .transpose()
        .map_err(|_| ProviderFailure::invalid_payload(provider))?;
    let artifact_id = artifact_id
        .map(ProviderResourceId::parse)
        .transpose()
        .map_err(|_| ProviderFailure::invalid_payload(provider))?;
    let version_id = version_id
        .map(ProviderResourceId::parse)
        .transpose()
        .map_err(|_| ProviderFailure::invalid_payload(provider))?;
    ProviderRef::new(
        provider.provider_id(),
        item_kind,
        resource_id,
        scope,
        artifact_id,
        artifact_kind,
        version_id,
        canonical_url,
    )
    .map_err(|_| ProviderFailure::invalid_payload(provider))
}

pub(crate) fn validate_source(provider: KnownProvider, source: &ProviderRef) -> ProviderResult<()> {
    if source.provider_id().as_str() != provider.as_str() || source.validate().is_err() {
        return Err(ProviderFailure::invalid_payload(provider));
    }
    match provider {
        KnownProvider::Nexus => {
            if source.item_kind() != ProviderItemKind::Mod
                || source.scope().is_none()
                || source.canonical_url().is_none()
            {
                return Err(ProviderFailure::invalid_payload(provider));
            }
        }
        KnownProvider::Local => {
            let hash = source.resource_id().as_str();
            if source.item_kind() != ProviderItemKind::LocalArchive
                || normalize_sha256(hash).as_deref() != Some(hash)
                || source.artifact_id().map(ProviderResourceId::as_str) != Some(hash)
                || source.artifact_kind() != ProviderArtifactKind::Archive
                || source.canonical_url().is_some()
            {
                return Err(ProviderFailure::invalid_payload(provider));
            }
        }
        KnownProvider::GameBanana | KnownProvider::ModDb => {
            if source.item_kind() != ProviderItemKind::Mod || source.canonical_url().is_none() {
                return Err(ProviderFailure::invalid_payload(provider));
            }
        }
        KnownProvider::GameJolt | KnownProvider::Itch => {
            if !matches!(
                source.item_kind(),
                ProviderItemKind::Game | ProviderItemKind::Mod
            ) || source.canonical_url().is_none()
            {
                return Err(ProviderFailure::invalid_payload(provider));
            }
        }
    }
    Ok(())
}

pub(crate) fn positive_numeric_id(value: Option<&Value>) -> Option<String> {
    let number = match value {
        Some(Value::Number(value)) => value.as_u64(),
        Some(Value::String(value)) => value.trim().parse::<u64>().ok(),
        _ => None,
    }?;
    (number > 0).then(|| number.to_string())
}

pub(crate) fn positive_numeric_alias(
    value: &Value,
    keys: &[&str],
    provider: KnownProvider,
) -> ProviderResult<Option<String>> {
    let mut identity = None;
    for key in keys {
        if let Some(raw) = value.get(*key) {
            let candidate = positive_numeric_id(Some(raw))
                .ok_or_else(|| ProviderFailure::invalid_payload(provider))?;
            if identity
                .as_deref()
                .is_some_and(|existing| existing != candidate)
            {
                return Err(ProviderFailure::invalid_payload(provider));
            }
            identity = Some(candidate);
        }
    }
    Ok(identity)
}

pub(crate) fn normalized_version_alias(
    value: &Value,
    keys: &[&str],
    provider: KnownProvider,
) -> ProviderResult<Option<String>> {
    let mut version = None;
    for key in keys {
        if let Some(raw) = value.get(*key) {
            let candidate = raw
                .as_str()
                .and_then(normalize_version_label)
                .ok_or_else(|| ProviderFailure::invalid_payload(provider))?;
            if version
                .as_deref()
                .is_some_and(|existing| existing != candidate)
            {
                return Err(ProviderFailure::invalid_payload(provider));
            }
            version = Some(candidate);
        }
    }
    Ok(version)
}

pub(crate) fn string_value(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(value)) => Some(value.clone()),
        Some(Value::Number(value)) => Some(value.to_string()),
        _ => None,
    }
}

pub(crate) fn normalize_sha256(value: &str) -> Option<String> {
    let value = value.trim();
    (value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
}

pub(crate) fn safe_file_name(value: &str, maximum: usize) -> Option<String> {
    safe_stable_basename(value, maximum)
}

pub(crate) fn optional_stable_text(value: Option<&str>, maximum: usize) -> Option<String> {
    value.and_then(|value| required_stable_text(value, maximum))
}

pub(crate) fn required_stable_text(value: &str, maximum: usize) -> Option<String> {
    required_plain_text(value, maximum).filter(|value| stable_text_allowed(value))
}

pub(crate) fn required_plain_text(value: &str, maximum: usize) -> Option<String> {
    if value.len() > maximum || value.chars().any(char::is_control) {
        return None;
    }
    let stripped = strip_markup(value);
    let normalized = normalize_whitespace(&stripped);
    (!normalized.is_empty() && normalized.len() <= maximum).then_some(normalized)
}

pub(crate) fn normalize_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_markup(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut inside_tag = false;
    for character in value.chars() {
        match character {
            '<' => inside_tag = true,
            '>' if inside_tag => {
                inside_tag = false;
                output.push(' ');
            }
            _ if !inside_tag => output.push(character),
            _ => {}
        }
    }
    output
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

pub(crate) fn version_contract_id(version: Option<&str>, fallback: &str) -> String {
    version
        .and_then(normalize_version_label)
        .as_deref()
        .filter(|value| ProviderResourceId::parse(value).is_ok())
        .unwrap_or(fallback)
        .to_owned()
}
