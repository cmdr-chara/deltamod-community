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

mod asset_protocol;
mod dispatch;

use asset_protocol::serve_asset;
#[cfg(test)]
use asset_protocol::{normalize_asset_uri, protocol_origin_allowed};
use dispatch::backend_invoke;
#[cfg(test)]
use dispatch::renderer_event;
pub(crate) use dispatch::{dispatch_domain, emit_runtime_events};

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
