use super::*;

pub(super) const UPDATE_ENDPOINT: &str =
    "https://github.com/cmdr-chara/deltamod/releases/latest/download/latest.json";

pub(crate) struct DownloadedUpdate {
    update: TauriUpdate,
    artifact: deltamod_updater_launch_runtime::update_download::VerifiedDownload,
}

pub(crate) struct TauriUpdaterHost {
    app: Option<tauri::AppHandle>,
    pending: Option<TauriUpdate>,
}

impl TauriUpdaterHost {
    pub(super) fn new(app: Option<tauri::AppHandle>) -> Self {
        Self { app, pending: None }
    }

    fn app(&self) -> Result<&tauri::AppHandle, UpdateError> {
        self.app
            .as_ref()
            .ok_or_else(|| UpdateError::Adapter("updater is not configured".into()))
    }
}

impl VerifiedUpdateHost for TauriUpdaterHost {
    type VerifiedPayload = DownloadedUpdate;

    fn check(&mut self) -> Result<Option<UpdateInfo>, UpdateError> {
        let updater = self
            .app()?
            .updater_builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(plugin_error)?;
        let update = tauri::async_runtime::block_on(updater.check()).map_err(plugin_error)?;
        self.pending = update;
        self.pending
            .as_ref()
            .map(|update| {
                UpdateInfo::available(
                    update.version.clone(),
                    Some(format!("Deltamod Community {}", update.version)),
                )
            })
            .transpose()
    }

    fn download_and_verify(
        &mut self,
        info: &UpdateInfo,
        max_bytes: u64,
        control: &UpdateControl,
        progress: &mut dyn FnMut(u64, Option<u64>) -> Result<(), UpdateError>,
    ) -> Result<Self::VerifiedPayload, UpdateError> {
        let update = self
            .pending
            .take()
            .ok_or_else(|| UpdateError::Adapter("checked update is unavailable".into()))?;
        if update.version != info.version {
            return Err(UpdateError::VersionMismatch);
        }
        let app = self.app()?;
        let public_key = app
            .config()
            .plugins
            .0
            .get("updater")
            .and_then(|config| config.get("pubkey"))
            .and_then(|key| key.as_str())
            .ok_or(UpdateError::InvalidMetadata("publisher key"))?;
        let artifact = tauri::async_runtime::block_on(
            deltamod_updater_launch_runtime::update_download::download_verified(
                &update.download_url,
                public_key,
                &update.signature,
                max_bytes,
                control,
                progress,
            ),
        )?;
        Ok(DownloadedUpdate { update, artifact })
    }

    fn install_verified(&mut self, payload: &Self::VerifiedPayload) -> Result<(), UpdateError> {
        payload
            .update
            .install(payload.artifact.as_bytes())
            .map_err(plugin_error)
    }
}

fn plugin_error(error: tauri_plugin_updater::Error) -> UpdateError {
    let message = error.to_string().chars().take(512).collect::<String>();
    match error {
        tauri_plugin_updater::Error::Minisign(_)
        | tauri_plugin_updater::Error::Base64(_)
        | tauri_plugin_updater::Error::SignatureUtf8(_) => {
            UpdateError::SignatureVerification(message)
        }
        _ => UpdateError::Adapter(message),
    }
}

#[derive(Clone)]
pub struct UpdateEvents(pub(crate) Option<tauri::AppHandle>);

impl UpdateEventSink for UpdateEvents {
    fn emit(&self, event: UpdateEvent) {
        let Some(app) = &self.0 else { return };
        let (name, payload) = match event {
            UpdateEvent::Available(info) => (
                "updateAvailable",
                json!({"update": info.update, "version": info.version, "releaseName": info.release_name}),
            ),
            UpdateEvent::Status(status) => (
                "updater-status",
                json!({"state": status.state, "available": status.available, "supported": status.supported, "version": status.version, "reason": status.reason}),
            ),
            UpdateEvent::Progress(progress) => (
                "updater-progress",
                json!({"operationId": progress.operation_id, "phase": progress.phase, "completed": progress.completed, "total": progress.total, "percentage": progress.percentage}),
            ),
        };
        let _ = app.emit(name, payload);
    }
}

pub(crate) type ShellUpdater = Updater<TrustedUpdateAdapter<TauriUpdaterHost>, UpdateEvents>;

pub(super) struct TauriGameLifecycle(pub(super) tauri::AppHandle);

impl GameLifecycle for TauriGameLifecycle {
    fn launched(&self) {
        if let Some(window) = self.0.get_webview_window("main") {
            let _ = window.hide();
        }
        let _ = self.0.emit("audio", false);
    }

    fn finished(&self, _success: bool) {
        if let Some(window) = self.0.get_webview_window("main") {
            let _ = window.show();
        }
        let _ = self.0.emit("audio", true);
        let _ = self.0.emit("page", "main");
    }

    fn steam_launched(&self) {
        self.0.exit(0);
    }
}
