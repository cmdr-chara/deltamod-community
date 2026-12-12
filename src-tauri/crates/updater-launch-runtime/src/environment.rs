use super::*;

pub(crate) fn valid_env_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}
pub(crate) fn is_secret_key(key: &str) -> bool {
    let k = key.to_ascii_uppercase();
    [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "PRIVATE_KEY",
        "API_KEY",
        "AUTH",
    ]
    .iter()
    .any(|needle| k.contains(needle))
}
pub fn sanitized_environment(explicit: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    explicit
        .iter()
        .filter(|(key, _)| !is_secret_key(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}
pub fn inherited_non_secret_environment() -> BTreeMap<String, String> {
    filtered_inherited_environment(env::vars_os())
}

pub(crate) fn filtered_inherited_environment(
    values: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> BTreeMap<String, String> {
    values
        .into_iter()
        .filter_map(|(key, value)| {
            let key = key.into_string().ok()?;
            if !allowed_inherited_key(&key) {
                return None;
            }
            Some((key, value.into_string().ok()?))
        })
        .collect()
}

pub(crate) fn allowed_inherited_key(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    matches!(
        key.as_str(),
        "PATH"
            | "PATHEXT"
            | "SYSTEMROOT"
            | "WINDIR"
            | "COMSPEC"
            | "TEMP"
            | "TMP"
            | "HOME"
            | "USERPROFILE"
            | "LANG"
            | "DISPLAY"
            | "WAYLAND_DISPLAY"
            | "XDG_RUNTIME_DIR"
            | "XAUTHORITY"
            | "WINEPREFIX"
            | "WINEARCH"
            | "WINEDLLOVERRIDES"
    ) || key.starts_with("LC_")
}
