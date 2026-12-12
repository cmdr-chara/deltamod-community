#[cfg(target_os = "linux")]
#[path = "linux_webkit.rs"]
mod linux_webkit;
#[path = "local_import.rs"]
mod local_import;
mod protocol;

pub(crate) use protocol::*;

use deltamod_protocol_domain::{
    parse_deep_link, CommunityAction, MAX_ID, MAX_QUEUE_ITEMS, MAX_URI_BYTES,
};
use deltamod_tools_runtime::{
    controller_mode_launch, verify_tool, OwnedProcess, ProcessRegistry, ToolKind,
};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    ffi::OsString,
    path::Path,
    process::{Command, Stdio},
    sync::Mutex,
    time::Duration,
};
use tauri::{
    menu::{Menu, MenuItem, Submenu},
    AppHandle, Emitter, Manager, WebviewWindow,
};
use tokio::sync::watch;

const CONTROLLER_FLAG: &str = "-controller";
const CONTROLLER_SHA256: &str = "04ACDBB53C96CD99B01FE53A0297AC06308DDAD14B5253A3AF4F9A319985AA45";
const CONTROLLER_EXIT_MENU_ID: &str = "exit-controller-mode";
const CONTROLLER_EXIT_ACCELERATOR: &str = "F11";
const COMMUNITY_PROTOCOL_PREFIX: &str = "deltamod-community://";
const PROTOCOL_FAILURE_MESSAGE: &str = "The GameBanana one-click request failed.";

pub struct ControllerMode {
    enabled: bool,
    executable: std::path::PathBuf,
    registry: ProcessRegistry,
    process: Mutex<Option<OwnedProcess>>,
    menu_labels: Mutex<Option<[String; 2]>>,
}

impl ControllerMode {
    pub fn new(resources: &Path) -> Self {
        let enabled =
            cfg!(target_os = "windows") && std::env::args_os().any(|arg| arg == CONTROLLER_FLAG);
        Self {
            enabled,
            executable: resources.join("tools").join("cmodeutil.exe"),
            registry: ProcessRegistry::default(),
            process: Mutex::new(None),
            menu_labels: Mutex::new(None),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn start(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        let mut process = self
            .process
            .lock()
            .map_err(|_| "controller mode unavailable")?;
        if process.is_some() {
            return Ok(());
        }
        let tool = verify_tool(
            &self.executable,
            ToolKind::ControllerMode,
            Some(CONTROLLER_SHA256),
        )
        .map_err(|_| "controller mode unavailable")?;
        *process = Some(
            self.registry
                .spawn_silent(&controller_mode_launch(&tool))
                .map_err(|_| "controller mode unavailable")?,
        );
        Ok(())
    }

    pub fn stop(&self) {
        if let Ok(mut process) = self.process.lock() {
            if let Some(process) = process.take() {
                let _ = process.terminate();
            }
        }
    }
}

impl Drop for ControllerMode {
    fn drop(&mut self) {
        self.registry.terminate_all();
    }
}

pub fn install_controller_exit_menu(window: &WebviewWindow) -> Result<(), &'static str> {
    install_localized_controller_menu(window, &controller_menu_labels())
}

fn controller_menu_labels() -> [String; 2] {
    [
        crate::localization::text("Exit controller mode"),
        crate::localization::text("View"),
    ]
}

fn install_localized_controller_menu(
    window: &WebviewWindow,
    labels: &[String; 2],
) -> Result<(), &'static str> {
    let app = window.app_handle();
    let exit = MenuItem::with_id(
        app,
        CONTROLLER_EXIT_MENU_ID,
        &labels[0],
        true,
        Some(CONTROLLER_EXIT_ACCELERATOR),
    )
    .map_err(|_| "controller mode menu unavailable")?;
    let view = Submenu::with_items(app, &labels[1], true, &[&exit])
        .map_err(|_| "controller mode menu unavailable")?;
    let menu = Menu::with_items(app, &[&view]).map_err(|_| "controller mode menu unavailable")?;
    window
        .set_menu(menu)
        .map_err(|_| "controller mode menu unavailable")?;
    Ok(())
}

// The renderer supplies the saved language after native window setup. Rebuild
// this small, app-owned menu only when its labels change, retaining fixed IDs
// and the exit accelerator. Ordinary backend calls do not replace the menu.
pub fn refresh_controller_menu(app: &AppHandle) {
    let Some(controller) = app.try_state::<ControllerMode>() else {
        return;
    };
    if !controller.enabled() {
        return;
    }
    let labels = controller_menu_labels();
    let Ok(mut previous) = controller.menu_labels.lock() else {
        return;
    };
    if previous.as_ref() == Some(&labels) {
        return;
    }
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    if install_localized_controller_menu(&window, &labels).is_ok() {
        *previous = Some(labels);
    }
}

fn controller_menu_event_allowed(controller_enabled: bool, menu_id: &str) -> bool {
    controller_enabled && menu_id == CONTROLLER_EXIT_MENU_ID
}

pub fn handle_controller_menu_event(app: &AppHandle, menu_id: &str) -> bool {
    let controller_enabled = app
        .try_state::<ControllerMode>()
        .is_some_and(|controller| controller.enabled());
    if !controller_menu_event_allowed(controller_enabled, menu_id) {
        return false;
    }
    let _ = app.emit("leave-controller-mode", leave_controller_mode_payload());
    true
}

pub fn leave_controller_mode_payload() -> Value {
    Value::Null
}

fn is_protocol_url(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    value.starts_with("deltamod://") || value.starts_with("deltamod-community://")
}

fn relaunch_args(args: impl IntoIterator<Item = OsString>, controller: bool) -> Vec<OsString> {
    let mut filtered: Vec<_> = args
        .into_iter()
        .filter(|arg| arg != CONTROLLER_FLAG)
        .filter(|arg| arg.to_str().is_none_or(|arg| !is_protocol_url(arg)))
        .collect();
    if controller {
        filtered.push(CONTROLLER_FLAG.into());
    }
    filtered
}

pub fn relaunch(app: &AppHandle, controller: bool) -> Result<(), String> {
    if !cfg!(target_os = "windows") {
        return Err("TAURI_COMMAND_UNAVAILABLE:controller-mode".into());
    }
    let executable = std::env::current_exe().map_err(|_| "controller mode unavailable")?;
    let args = relaunch_args(std::env::args_os().skip(1), controller);
    Command::new(executable)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "controller mode unavailable")?;
    protocol_shutdown(app);
    app.exit(0);
    Ok(())
}

#[cfg(test)]
mod tests;
