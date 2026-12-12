#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![forbid(unsafe_code)]

mod channels;
mod controller;
mod error;
mod installer;
mod localization;
mod profile_registry;
mod provider_cache;
mod resize_alert;
mod smoke;
mod state;

use base64::Engine;
use deltamod_asset_runtime::{headers, plan_range, Body, Error as AssetError, Range};
use http::{Request, Response, StatusCode};
use serde_json::{json, Value};
#[cfg(windows)]
use std::sync::Mutex;
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::Read,
    path::{Path, PathBuf},
    str::FromStr,
    thread,
    time::Duration,
};
use tauri::{AppHandle, Emitter, Manager, UriSchemeContext, WebviewWindow};

use installer::{
    default_installer_directory, download_and_install, installer_asset_url, is_installer_mode,
    launch_installed_application,
};
use resize_alert::{
    handle_resize_alert_main_thread_action, resize_alert_window_event, ResizeAlertCoalescer,
    ResizeAlertMainThreadAction, ResizeAlertWindowEvent,
};
#[cfg(test)]
use smoke::{validate_smoke_evidence_path, SMOKE_CAPABILITY_FILE, SMOKE_PROTOCOL_FILE};
pub(crate) use smoke::{write_protocol_queue_smoke_evidence, write_protocol_smoke_evidence};
use smoke::{write_smoke_capability_evidence, SMOKE_DATA_ROOT_ENV};

#[derive(Default)]
struct TaskbarIconState {
    #[cfg(windows)]
    icon: Mutex<Option<deltamod_windows_taskbar_icon::TaskbarIcon>>,
}

#[cfg(any(target_os = "windows", target_os = "android"))]
const MAIN_ORIGIN: &str = "http://tauri.localhost";
#[cfg(not(any(target_os = "windows", target_os = "android")))]
const MAIN_ORIGIN: &str = "tauri://localhost";

fn configured_data_dir<I>(
    default: PathBuf,
    args: I,
    expected_override: Option<OsString>,
) -> Result<PathBuf, &'static str>
where
    I: IntoIterator<Item = OsString>,
{
    let mut selected: Option<PathBuf> = None;
    let mut arguments = args.into_iter();
    while let Some(argument) = arguments.next() {
        if argument == OsStr::new("--data-root") {
            let value = arguments.next().ok_or("data root argument missing")?;
            if selected.replace(PathBuf::from(value)).is_some() {
                return Err("duplicate data root argument");
            }
            continue;
        }
        if let Some(argument) = argument.to_str() {
            if let Some(value) = argument.strip_prefix("--data-root=") {
                if value.is_empty() {
                    return Err("data root argument missing");
                }
                if selected.replace(PathBuf::from(value)).is_some() {
                    return Err("duplicate data root argument");
                }
            }
        }
    }

    let Some(selected) = selected else {
        return Ok(default);
    };
    let expected = expected_override.ok_or("data root override unavailable")?;
    let expected = PathBuf::from(expected);
    if !selected.is_absolute() || !expected.is_absolute() {
        return Err("data root override must be absolute");
    }
    let selected = selected
        .canonicalize()
        .map_err(|_| "data root override unavailable")?;
    let expected = expected
        .canonicalize()
        .map_err(|_| "data root override unavailable")?;
    if selected != expected {
        return Err("data root override mismatch");
    }
    let metadata = selected
        .symlink_metadata()
        .map_err(|_| "data root override unavailable")?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err("data root override must be a directory");
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err("data root override cannot be a reparse point");
        }
    }
    Ok(selected)
}

fn protocol_error(error: AssetError) -> StatusCode {
    match error {
        AssetError::NotFound => StatusCode::NOT_FOUND,
        AssetError::Io => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::FORBIDDEN,
    }
}

fn empty_response(status: StatusCode) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        .header("content-length", "0")
        .body(Vec::new())
        .expect("static response headers are valid")
}

fn normalize_asset_uri(uri: &str, scheme: &str) -> Option<String> {
    let internal_scheme = scheme.trim_end_matches("prot");
    if uri.starts_with(scheme) {
        return Some(uri.replacen(scheme, internal_scheme, 1));
    }
    let path = uri.strip_prefix(&format!("http://{scheme}.localhost/"))?;
    let (host, path) = path.split_once('/')?;
    Some(format!("{internal_scheme}://{host}/{path}"))
}

fn protocol_origin_allowed(request: &Request<Vec<u8>>) -> bool {
    request
        .headers()
        .get("origin")
        .and_then(|value| value.to_str().ok())
        .is_none_or(|origin| origin == MAIN_ORIGIN)
}

fn serve_asset<R: tauri::Runtime>(
    context: UriSchemeContext<'_, R>,
    request: Request<Vec<u8>>,
    scheme: &'static str,
) -> Response<Vec<u8>> {
    if context.webview_label() != "main" || !protocol_origin_allowed(&request) {
        return empty_response(StatusCode::FORBIDDEN);
    }
    let Some(raw) = normalize_asset_uri(&request.uri().to_string(), scheme) else {
        return empty_response(StatusCode::FORBIDDEN);
    };
    let state = context.app_handle().state::<state::AppState>();
    let plan = match state.assets.resolve(&raw) {
        Ok(plan) => plan,
        Err(error) => return empty_response(protocol_error(error)),
    };
    let range_header = request.headers().get("range").and_then(|v| v.to_str().ok());
    let response_headers = match headers(&plan, range_header) {
        Ok(value) => value,
        Err(error) => return empty_response(protocol_error(error)),
    };
    if response_headers.status == 416 {
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header("content-length", "0")
            .header(
                "content-range",
                response_headers.content_range.unwrap_or_default(),
            )
            .body(Vec::new())
            .expect("static response headers are valid");
    }
    let file = match state.assets.open(&plan) {
        Ok(file) => file,
        Err(error) => return empty_response(protocol_error(error)),
    };
    let range = match plan_range(range_header, plan.length) {
        Ok(range @ (Range::Full | Range::Partial { .. })) => range,
        _ => return empty_response(StatusCode::RANGE_NOT_SATISFIABLE),
    };
    let mut body = match Body::new(file, range, plan.length) {
        Ok(body) => body,
        Err(error) => return empty_response(protocol_error(error)),
    };
    let mut bytes = Vec::new();
    if body
        .by_ref()
        .take(response_headers.content_length)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return empty_response(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let mut builder = Response::builder()
        .status(StatusCode::from_u16(response_headers.status).unwrap_or(StatusCode::OK))
        .header("content-type", response_headers.content_type)
        .header("content-length", response_headers.content_length)
        .header("accept-ranges", response_headers.accept_ranges)
        .header("access-control-allow-origin", MAIN_ORIGIN);
    if let Some(value) = response_headers.content_range {
        builder = builder.header("content-range", value);
    }
    builder
        .body(bytes)
        .expect("static response headers are valid")
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum BackendChannel {
    DiagnosticInfo,
    InstallerMode,
    InstallerInfo,
    InstallerInstall,
    InstallerLaunch,
    InstallerMinimize,
    InstallerQuit,
    GetOs,
    IsDevMode,
    IsPackaged,
    Log,
    LoginGamebanana,
    Minimize,
    Quit,
    Restart,
    IsControllerMode,
    ControllerModeOn,
    ControllerModeOff,
    SetAppIcon,
    ShakeEasterEggWindow,
    ShowWindow,
    ToggleFullscreen,
    Version,
    Implemented(String),
}

impl FromStr for BackendChannel {
    type Err = ();
    fn from_str(channel: &str) -> Result<Self, Self::Err> {
        let known = match channel {
            "diagnosticInfo" => Self::DiagnosticInfo,
            "isInstallerMode" => Self::InstallerMode,
            "installerInfo" => Self::InstallerInfo,
            "installerInstall" => Self::InstallerInstall,
            "installerLaunch" => Self::InstallerLaunch,
            "installerMinimize" => Self::InstallerMinimize,
            "installerQuit" => Self::InstallerQuit,
            "getOS" => Self::GetOs,
            "isDevMode" => Self::IsDevMode,
            "isPackaged" => Self::IsPackaged,
            "log" => Self::Log,
            "loginGamebanana" => Self::LoginGamebanana,
            "minimizeMe" => Self::Minimize,
            "quitCommunityForEasterEgg" => Self::Quit,
            "restartCommunity" => Self::Restart,
            "isCMode" => Self::IsControllerMode,
            "cmode-on" => Self::ControllerModeOn,
            "cmode-off" => Self::ControllerModeOff,
            "setAppIcon" => Self::SetAppIcon,
            "shakeCommunityWindowForEasterEgg" => Self::ShakeEasterEggWindow,
            "showWindow" => Self::ShowWindow,
            "toggleFullscreen" => Self::ToggleFullscreen,
            "version" => Self::Version,
            "getUniqueFlag"
            | "setUniqueFlag"
            | "benchmark:rendererReady"
            | "storage:getUsage"
            | "storage:clearCache"
            | "storage:deleteRecoveryData"
            | "htmlAlert_outwin"
            | "isBaked"
            | "modSources:getProviders"
            | "modSources:browse"
            | "modSources:nexusStatus"
            | "modSources:validateUrl"
            | "modSources:startNexusSso"
            | "modSources:cancelNexusSso"
            | "modSources:clearNexusKey"
            | "modSources:open"
            | "modSources:downloadNexus"
            | "getInstallations"
            | "getSystemIndex"
            | "getMaxExistingIndex"
            | "isCurrentIndexSteam"
            | "removeSteamIntegration"
            | "protocol:parseDeepLink"
            | "protocol:planRange"
            | "protocol:queueDeepLink"
            | "protocol:rendererReady"
            | "getModList"
            | "getModListFull"
            | "lifecycle:getInstalledMods"
            | "lifecycle:getOperationStatus"
            | "lifecycle:listProfiles"
            | "lifecycle:importProfileLockfile"
            | "lifecycle:exportProfileLockfile"
            | "lifecycle:createProfileFromCurrent"
            | "lifecycle:getActiveProfile"
            | "lifecycle:switchProfile"
            | "lifecycle:updateMod"
            | "lifecycle:verifyMod"
            | "lifecycle:repairMod"
            | "lifecycle:restoreLastWorkingState"
            | "lifecycle:uninstallMod"
            | "howManyMods"
            | "getModState"
            | "toggleModState"
            | "setModVariant"
            | "removeMod"
            | "getThemes"
            | "getTheme"
            | "setTheme"
            | "renameCustomTheme"
            | "deleteCustomTheme"
            | "getSponsor"
            | "fetchSharedVariable"
            | "getOfficialProfileSummary"
            | "cancelOfficialProfileImport"
            | "getModImage"
            | "logoutGamebanana"
            | "eraseGamebananaCache"
            | "openCommunityMaintainerProfile"
            | "openSysFolder"
            | "openModFolder"
            | "validateGamebananaToken"
            | "getGamebananaPic"
            | "getGamebananaID"
            | "getGamebananaUserinfo"
            | "startGame"
            | "getCurrentGameInfo"
            | "getGameInfo"
            | "getAvailableGames"
            | "loadedDeltarune"
            | "leaveCommentGamebanana"
            | "gbLikeMod"
            | "gamebanana_getCollections"
            | "gamebanana_createCollection"
            | "gamebanana_deleteCollection"
            | "gamebanana_importToCollection"
            | "gamebanana_downloadAllInCollection"
            | "createInstallLink"
            | "chooseTheme"
            | "importOfficialProfile"
            | "undertaleModTool:choose"
            | "referenceFiles:status"
            | "referenceFiles:choose"
            | "referenceFiles:discover"
            | "browseFile"
            | "locateDelta"
            | "importTheme"
            | "createNewInstallation"
            | "repairInstallation"
            | "reimportInstallation"
            | "deleteSystemIndex"
            | "setInstallationCName"
            | "changeSystemIndex"
            | "openInstallationFolder"
            | "downloadGame"
            | "cancelGameImport"
            | "patchAndRun"
            | "precalcGameHashes"
            | "importMod"
            | "shouldGoIM"
            | "getEditionByIndex"
            | "executeArgumentCmd"
            | "installDeltamodCLI"
            | "openFlagDatabase"
            | "dlmodURL" => Self::Implemented(channel.to_owned()),
            "undertaleModTool:status"
            | "fireUpdate"
            | "start-update"
            | "cancel-update"
            | "ignore-update"
            | "updater-status" => Self::Implemented(channel.to_owned()),
            _ => return Err(()),
        };
        Ok(known)
    }
}

fn platform_name() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

fn os_details() -> Value {
    let info = os_info::get();
    json!({"platform": platform_name(), "release": info.version().to_string(), "version": info.to_string()})
}

fn schedule_exit(app: AppHandle, restart: bool) {
    controller::protocol_shutdown(&app);
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        if restart {
            app.restart();
        } else {
            app.exit(0);
        }
    });
}

fn set_app_icon(_app: &AppHandle, window: &WebviewWindow, data: &[Value]) -> Result<Value, String> {
    const PREFIX: &str = "data:image/png;base64,";
    const MAX_ENCODED_BYTES: usize = 96 * 1024;
    let encoded = data
        .first()
        .and_then(Value::as_str)
        .and_then(|value| value.strip_prefix(PREFIX))
        .filter(|value| !value.is_empty() && value.len() <= MAX_ENCODED_BYTES)
        .ok_or_else(|| error::invalid("setAppIcon"))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| error::invalid("setAppIcon"))?;
    if bytes.len() < 24 || bytes[..8] != *b"\x89PNG\r\n\x1a\n" {
        return Err(error::invalid("setAppIcon"));
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().map_err(|_| error::internal())?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().map_err(|_| error::internal())?);
    if !(16..=512).contains(&width) || !(16..=512).contains(&height) {
        return Err(error::invalid("setAppIcon"));
    }
    let icon = tauri::image::Image::from_bytes(&bytes).map_err(|_| error::invalid("setAppIcon"))?;
    window
        .set_icon(icon.clone())
        .map_err(|_| error::internal())?;
    #[cfg(windows)]
    {
        let hwnd = window.hwnd().map_err(|_| error::internal())?.0 as isize;
        let taskbar_icon = deltamod_windows_taskbar_icon::TaskbarIcon::set_for_window(
            hwnd,
            icon.rgba(),
            icon.width(),
            icon.height(),
        )
        .map_err(|_| error::internal())?;
        let icon_state = _app.state::<TaskbarIconState>();
        let mut current = icon_state.icon.lock().map_err(|_| error::internal())?;
        *current = Some(taskbar_icon);
    }
    Ok(Value::Null)
}

fn dispatch(
    app: &AppHandle,
    window: &WebviewWindow,
    channel: BackendChannel,
    data: &[Value],
) -> Result<Value, String> {
    let state = app.state::<state::AppState>();
    match channel {
        BackendChannel::Version => Ok(json!(app.package_info().version.to_string())),
        BackendChannel::GetOs => Ok(os_details()),
        BackendChannel::IsPackaged => Ok(json!(!cfg!(debug_assertions))),
        BackendChannel::IsDevMode => Ok(json!(cfg!(debug_assertions))),
        BackendChannel::DiagnosticInfo => Ok(json!(format!(
            "Deltamod Community {} - Tauri shell on {} - {} mode",
            app.package_info().version,
            platform_name(),
            if cfg!(debug_assertions) {
                "development"
            } else {
                "packaged"
            }
        ))),
        BackendChannel::InstallerMode
        | BackendChannel::InstallerInfo
        | BackendChannel::InstallerInstall
        | BackendChannel::InstallerLaunch
        | BackendChannel::InstallerMinimize
        | BackendChannel::InstallerQuit => Err(error::unavailable("installer")),
        BackendChannel::Minimize => window
            .minimize()
            .map(|_| Value::Null)
            .map_err(|_| error::internal()),
        BackendChannel::ToggleFullscreen => {
            let full = window.is_fullscreen().map_err(|_| error::internal())?;
            window
                .set_fullscreen(!full)
                .map(|_| Value::Null)
                .map_err(|_| error::internal())
        }
        BackendChannel::ShowWindow => window
            .show()
            .map(|_| Value::Null)
            .map_err(|_| error::internal()),
        BackendChannel::Restart => {
            schedule_exit(app.clone(), true);
            Ok(Value::Null)
        }
        BackendChannel::IsControllerMode => {
            Ok(json!(app.state::<controller::ControllerMode>().enabled()))
        }
        BackendChannel::ControllerModeOn => {
            controller::relaunch(app, true)?;
            Ok(Value::Null)
        }
        BackendChannel::ControllerModeOff => {
            controller::relaunch(app, false)?;
            Ok(Value::Null)
        }
        BackendChannel::SetAppIcon => set_app_icon(app, window, data),
        BackendChannel::ShakeEasterEggWindow => shake_easter_egg_window(window, &state, data),
        BackendChannel::Quit => {
            schedule_exit(app.clone(), false);
            Ok(json!({"closing":true}))
        }
        BackendChannel::Log => {
            let message = data
                .first()
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(2048)
                .collect::<String>();
            let level = data
                .get(1)
                .and_then(Value::as_str)
                .unwrap_or("LOG")
                .chars()
                .take(32)
                .collect::<String>();
            eprintln!("[{level}] [renderer] {message}");
            Ok(Value::Null)
        }
        BackendChannel::LoginGamebanana => Err(error::internal()),
        BackendChannel::Implemented(name) => {
            let value = dispatch_domain(app, &state, &name, data)?;
            emit_runtime_events(app, &state);
            Ok(value)
        }
    }
}

fn dispatch_domain(
    app: &AppHandle,
    state: &state::AppState,
    name: &str,
    data: &[Value],
) -> Result<Value, String> {
    let dialogs = deltamod_tauri_os_adapters::tauri_adapter::TauriDialogBackend::new(app)
        .with_translator(crate::localization::text);
    if name == "gamebanana_downloadAllInCollection" {
        let token = channels::auth::token(state)?;
        return channels::import_download::restore_gamebanana_collection(
            app, state, &dialogs, token, data,
        );
    }
    if let Some(value) = channels::dialogs::dispatch(app, state, &dialogs, name, data)? {
        return Ok(value);
    }
    if let Some(value) = channels::reference_files::dispatch(state, &dialogs, name, data)? {
        return Ok(value);
    }
    if let Some(value) = channels::nexus_download::dispatch(app, state, &dialogs, name, data)? {
        return Ok(value);
    }
    if let Some(value) = channels::import_download::dispatch(app, state, &dialogs, name, data)? {
        return Ok(value);
    }
    if let Some(value) = channels::patching::dispatch(app, state, name, data)? {
        return Ok(value);
    }
    if let Some(value) = channels::workflows::dispatch(app, state, name, data)? {
        return Ok(value);
    }
    if let Some(value) = channels::game::dispatch(state, name, data)? {
        return Ok(value);
    }
    if let Some(value) = channels::auth::dispatch(state, name, data)? {
        return Ok(value);
    }
    if let Some(value) = channels::updater::dispatch(state, name, data)? {
        return Ok(value);
    }
    if let Some(value) = channels::lifecycle::dispatch(state, name, data)? {
        return Ok(value);
    }
    if let Some(value) = channels::runtime::dispatch(state, name, data)? {
        return Ok(value);
    }
    if let Some(value) = channels::system::dispatch(app, state, name, data)? {
        return Ok(value);
    }
    if let Some(value) = channels::installations::dispatch(state, name, data)? {
        return Ok(value);
    }
    if let Some(value) = channels::mods::dispatch(app, state, name, data)? {
        return Ok(value);
    }
    if let Some(value) = channels::protocol::dispatch(state, name, data)? {
        return Ok(value);
    }
    Err(error::unavailable(name))
}

fn renderer_event(
    event: deltamod_mods_themes_runtime::EventIntent,
) -> Option<(&'static str, Value)> {
    use deltamod_mods_themes_runtime::EventIntent;
    match event {
        EventIntent::ModsChanged => Some(("refresh", Value::Null)),
        EventIntent::ModStateChanged { .. } => None,
        EventIntent::ThemesChanged | EventIntent::ActiveThemeChanged { .. } => {
            Some(("themeChange", Value::Null))
        }
        EventIntent::PreferencesChanged
        | EventIntent::SharedChanged
        | EventIntent::SponsorsChanged => Some(("refresh", Value::Null)),
    }
}

fn emit_runtime_events(app: &AppHandle, state: &state::AppState) {
    for event in state.mods_themes.drain_events() {
        if let Some((name, payload)) = renderer_event(event) {
            let _ = app.emit(name, payload);
        }
    }
}

fn shake_easter_egg_window(
    window: &WebviewWindow,
    state: &state::AppState,
    data: &[Value],
) -> Result<Value, String> {
    let phase = data
        .first()
        .and_then(Value::as_str)
        .ok_or_else(|| error::invalid("shakeCommunityWindowForEasterEgg"))?;
    let native = !(cfg!(target_os = "linux")
        && (std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var("XDG_SESSION_TYPE")
                .is_ok_and(|value| value.eq_ignore_ascii_case("wayland"))));
    let config: Option<(u64, &'static [(i32, i32)])> = match phase {
        "stop" => None,
        "slash" => Some((46, &[(-10, 0), (8, 0), (-7, 1), (11, -1)])),
        "numbers" => Some((
            38,
            &[(-15, 0), (13, 1), (-11, -1), (16, 0), (-8, 1), (10, -1)],
        )),
        _ => return Err(error::invalid("shakeCommunityWindowForEasterEgg")),
    };
    let mut shake = state
        .easter_egg_window
        .lock()
        .map_err(|_| error::internal())?;
    shake.generation = shake.generation.wrapping_add(1);
    let generation = shake.generation;
    let Some((interval_ms, offsets)) = config else {
        let origin = shake.origin.take();
        drop(shake);
        let restored = origin.is_some_and(|(x, y)| {
            window
                .set_position(tauri::PhysicalPosition::new(x, y))
                .is_ok()
        });
        return Ok(json!({ "phase": phase, "native": native, "restored": restored }));
    };
    if !native {
        shake.origin = None;
        return Ok(json!({ "phase": phase, "native": false }));
    }
    if shake.origin.is_none() {
        let position = window.outer_position().map_err(|_| error::internal())?;
        shake.origin = Some((position.x, position.y));
    }
    let origin = shake.origin.ok_or_else(error::internal)?;
    drop(shake);
    let window = window.clone();
    let app_state = state.easter_egg_window.clone();
    // The bounded worker self-terminates after the encounter's longest visual
    // phase even if renderer cleanup is lost. A later phase invalidates it by
    // generation before the next position write.
    thread::spawn(move || {
        for tick in 0..260usize {
            let Ok(state) = app_state.lock() else {
                return;
            };
            if state.generation != generation || state.origin != Some(origin) {
                return;
            }
            let (x, y) = offsets[tick % offsets.len()];
            if window
                .set_position(tauri::PhysicalPosition::new(origin.0 + x, origin.1 + y))
                .is_err()
            {
                return;
            }
            drop(state);
            thread::sleep(Duration::from_millis(interval_ms));
        }
        if let Ok(mut state) = app_state.lock() {
            if state.generation == generation && state.origin == Some(origin) {
                state.generation = state.generation.wrapping_add(1);
                state.origin = None;
                let _ = window.set_position(tauri::PhysicalPosition::new(origin.0, origin.1));
            }
        }
    });
    Ok(json!({ "phase": phase, "native": true }))
}

#[tauri::command]
async fn backend_invoke(
    app: AppHandle,
    window: WebviewWindow,
    channel: String,
    data: Option<Value>,
    locale: Option<String>,
) -> Result<Value, String> {
    if window.label() != "main" {
        return Err("TAURI_WINDOW_NOT_ALLOWED".to_owned());
    }
    if let Some(locale) = locale.as_deref() {
        localization::set_language(locale);
        controller::refresh_controller_menu(&app);
    }
    if channel.len() > error::MAX_CHANNEL_BYTES || !channel.is_ascii() {
        return Err(error::unavailable("unknown"));
    }
    let data = data.unwrap_or_else(|| Value::Array(Vec::new()));
    let data = data.as_array().ok_or_else(|| error::invalid("backend"))?;
    if data.len() > 32 {
        return Err(error::invalid("backend"));
    }
    if channel == "protocol:rendererReady" {
        return controller::protocol_renderer_handshake(&app, data);
    }
    let parsed = BackendChannel::from_str(&channel).map_err(|()| error::unavailable("unknown"))?;
    match parsed {
        BackendChannel::InstallerMode => return Ok(json!(is_installer_mode())),
        BackendChannel::InstallerInfo => {
            if !is_installer_mode() {
                return Err(error::unavailable("installer"));
            }
            return Ok(json!({
                "version": app.package_info().version.to_string(),
                "assetUrl": installer_asset_url(),
                "defaultInstallDir": default_installer_directory(&app).to_string_lossy(),
            }));
        }
        BackendChannel::InstallerInstall => {
            if !is_installer_mode() {
                return Err(error::unavailable("installer"));
            }
            let directory = data
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| error::invalid("installerInstall"))?;
            return download_and_install(app, directory.to_owned()).await;
        }
        BackendChannel::InstallerLaunch => {
            if !is_installer_mode() {
                return Err(error::unavailable("installer"));
            }
            let directory = data
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| error::invalid("installerLaunch"))?;
            launch_installed_application(directory)?;
            return Ok(Value::Null);
        }
        BackendChannel::InstallerMinimize => {
            if !is_installer_mode() {
                return Err(error::unavailable("installer"));
            }
            window.minimize().map_err(|_| error::internal())?;
            return Ok(Value::Null);
        }
        BackendChannel::InstallerQuit => {
            if !is_installer_mode() {
                return Err(error::unavailable("installer"));
            }
            app.exit(0);
            return Ok(Value::Null);
        }
        _ => {}
    }
    if parsed == BackendChannel::LoginGamebanana {
        channels::auth::login(app).await
    } else {
        let data = data.clone();
        tauri::async_runtime::spawn_blocking(move || dispatch(&app, &window, parsed, &data))
            .await
            .map_err(|_| error::internal())?
    }
}

fn main() {
    let app = tauri::Builder::default()
        .manage(ResizeAlertCoalescer::default())
        .manage(TaskbarIconState::default())
        .manage(controller::ProtocolLaunchState::default())
        // Single-instance must be registered before deep-link so a protocol
        // launch aimed at an already-running process is validated and queued
        // by the existing Rust protocol domain instead of opening another data
        // root.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            controller::protocol_second_instance(app, argv);
        }))
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_opener::Builder::new()
                .open_js_links_on_click(false)
                .build(),
        )
        .plugin(tauri_plugin_dialog::init())
        .register_uri_scheme_protocol("themeprot", |context, request| {
            serve_asset(context, request, "themeprot")
        })
        .register_uri_scheme_protocol("packet", |context, request| {
            serve_asset(context, request, "packet")
        })
        .on_page_load(|webview, payload| {
            if webview.label() != "main" {
                return;
            }
            match payload.event() {
                tauri::webview::PageLoadEvent::Started => {
                    controller::protocol_renderer_loading(webview.app_handle())
                }
                tauri::webview::PageLoadEvent::Finished => {
                    controller::protocol_renderer_finished(webview.app_handle());
                    if let Some(state) = webview.app_handle().try_state::<state::AppState>() {
                        if let Err(code) =
                            write_smoke_capability_evidence(webview.app_handle(), &state)
                        {
                            eprintln!("[packaged-smoke] {code}");
                        }
                    }
                }
            }
        })
        .on_menu_event(|app, event| {
            controller::handle_controller_menu_event(app, event.id().as_ref());
        })
        .setup(|app| {
            let default_data_dir = app
                .path()
                .app_data_dir()
                .map_err(|_| "state root unavailable")?;
            let data_dir = configured_data_dir(
                default_data_dir,
                std::env::args_os().skip(1),
                std::env::var_os(SMOKE_DATA_ROOT_ENV),
            )?;
            let resource_dir = app
                .path()
                .resource_dir()
                .map_err(|_| "state root unavailable")?;
            if !is_installer_mode() {
                let app_state = state::AppState::initialize_with_app(
                    data_dir,
                    resource_dir.clone(),
                    app.handle().clone(),
                )
                .map_err(|_| "state root unavailable")?;
                if let Err(code) = channels::lifecycle::recover_startup(&app_state) {
                    app_state
                        .startup_recovery_errors
                        .lock()
                        .map_err(|_| "startup recovery state unavailable")?
                        .push(code);
                }
                if app_state
                    .patching
                    .recover_startup_lifecycle(&deltamod_patching_runtime::LifecycleStorageRoots {
                        store: app_state.data_root.root.join("lifecycle-store"),
                        workspace: app_state.data_root.root.join("lifecycle-workspaces"),
                    })
                    .is_err()
                {
                    app_state
                        .startup_recovery_errors
                        .lock()
                        .map_err(|_| "startup recovery state unavailable")?
                        .push("PATCH_STARTUP_RECOVERY_BLOCKED".into());
                }
                if channels::system::enforce_storage_retention(&app_state).is_err() {
                    app_state
                        .startup_recovery_errors
                        .lock()
                        .map_err(|_| "startup recovery state unavailable")?
                        .push("STORAGE_RETENTION_BLOCKED".into());
                }
                app.manage(app_state);
                controller::protocol_app_ready(app.handle());
            }
            let controller = controller::ControllerMode::new(&resource_dir);
            if !is_installer_mode() && controller.enabled() {
                if let Some(window) = app.get_webview_window("main") {
                    window
                        .set_fullscreen(true)
                        .map_err(|_| "controller mode unavailable")?;
                    if window
                        .is_focused()
                        .map_err(|_| "controller mode unavailable")?
                    {
                        controller
                            .start()
                            .map_err(|_| "controller mode unavailable")?;
                    }
                    controller::install_controller_exit_menu(&window)?;
                }
            }
            app.manage(controller);
            Ok(())
        })
        .on_window_event(|window, event| {
            let resize_event = resize_alert_window_event(window.label(), event);
            if resize_event == ResizeAlertWindowEvent::Destroyed {
                controller::protocol_shutdown(window.app_handle());
            }
            if let Some(coalescer) = window.app_handle().try_state::<ResizeAlertCoalescer>() {
                match resize_event {
                    ResizeAlertWindowEvent::Resized => coalescer.resized(window),
                    ResizeAlertWindowEvent::Destroyed => {
                        handle_resize_alert_main_thread_action(
                            &coalescer,
                            ResizeAlertMainThreadAction::Destroyed,
                            || {},
                        );
                    }
                    ResizeAlertWindowEvent::Ignore => {}
                }
            }
            if let Some(controller) = window
                .app_handle()
                .try_state::<controller::ControllerMode>()
            {
                match event {
                    tauri::WindowEvent::Focused(true) => {
                        let _ = controller.start();
                    }
                    tauri::WindowEvent::Focused(false) | tauri::WindowEvent::Destroyed => {
                        controller.stop()
                    }
                    _ => {}
                }
            }
        })
        .invoke_handler(tauri::generate_handler![backend_invoke])
        .build(tauri::generate_context!())
        .expect("failed to build Deltamod Tauri shell");
    app.run(|app, event| {
        if matches!(
            event,
            tauri::RunEvent::Exit | tauri::RunEvent::ExitRequested { .. }
        ) {
            if let Some(state) = app.try_state::<state::AppState>() {
                state.updater_control.cancel();
            }
            controller::protocol_shutdown(app);
        }
    });
}

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
