use super::*;

pub(super) fn dispatch(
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

pub(super) fn dispatch_domain(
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

pub(super) fn renderer_event(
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

pub(super) fn emit_runtime_events(app: &AppHandle, state: &state::AppState) {
    for event in state.mods_themes.drain_events() {
        if let Some((name, payload)) = renderer_event(event) {
            let _ = app.emit(name, payload);
        }
    }
}

pub(super) fn shake_easter_egg_window(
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
pub(super) async fn backend_invoke(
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
