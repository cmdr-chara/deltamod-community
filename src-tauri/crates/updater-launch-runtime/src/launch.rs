use super::*;

impl GameRuntime {
    pub fn reserve_launch(&self) -> Result<LaunchReservation<'_>, GameError> {
        let mut state = self
            .process
            .lock()
            .map_err(|_| GameError::RuntimeUnavailable)?;
        if state.running || state.reserved {
            return Err(GameError::AlreadyRunning);
        }
        state.reserved = true;
        state.generation = state.generation.wrapping_add(1);
        Ok(LaunchReservation {
            runtime: self,
            generation: state.generation,
            launched: false,
        })
    }

    pub fn launch_game(&self) -> Result<LaunchDisposition, GameError> {
        self.reserve_launch()?.launch()
    }

    pub(crate) fn launch_reserved(&self) -> Result<LaunchDisposition, GameError> {
        let store = self.store()?;
        let id = store
            .get("gamePid")
            .and_then(Value::as_str)
            .ok_or(GameError::InstallationUnavailable)?;
        let game = self
            .game_by_id(id)?
            .ok_or(GameError::InstallationUnavailable)?;
        let resolution = self.resolve_installation(&store, &game)?;

        if store.get("isSteam").and_then(Value::as_bool) == Some(true) {
            let app_id = store
                .get("steamAppId")
                .and_then(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| value.as_u64().map(|n| n.to_string()))
                })
                .filter(|id| {
                    !id.is_empty() && id.len() <= 12 && id.bytes().all(|b| b.is_ascii_digit())
                })
                .and_then(|id| id.parse::<u32>().ok())
                .filter(|id| *id > 0)
                .ok_or(GameError::InvalidSteamAppId)?;
            let uri = SteamUri::parse(format!("steam://rungameid/{app_id}"))
                .or_else(|_| SteamUri::run(app_id))
                .map_err(|_| GameError::InvalidSteamAppId)?;
            self.steam.open(&uri).map_err(|_| GameError::LaunchFailed)?;
            self.process
                .lock()
                .map_err(|_| GameError::RuntimeUnavailable)?
                .running = true;
            // This acknowledges a Steam handoff, not ownership of a game process.
            // Production exits through this callback; do not restore on opener exit.
            self.lifecycle.steam_launched();
            // Retain exclusion until shutdown; Steam is not a reaped child.
            return Ok(LaunchDisposition::SteamHandoff);
        }

        if self.config.host == HostPlatform::Linux
            && resolution.platform == "win32"
            && store
                .get("linuxLauncher")
                .is_some_and(|value| !value.is_null())
        {
            // Electron permits an arbitrary persisted command here. Reproducing that
            // behavior would turn profile data into a command-execution primitive.
            return Err(GameError::ConfiguredLauncherUnsupported);
        }

        let spec = resolution.launch_spec(self.config.host)?;
        let mut state = self
            .process
            .lock()
            .map_err(|_| GameError::RuntimeUnavailable)?;
        let child = self
            .spawner
            .spawn(&spec)
            .map_err(|_| GameError::LaunchFailed)?;
        state.running = true;
        let generation = state.generation;
        drop(state);
        self.lifecycle.launched();

        let process = Arc::clone(&self.process);
        let lifecycle = Arc::clone(&self.lifecycle);
        let child = Arc::new(Mutex::new(Some(child)));
        let waiter_child = Arc::clone(&child);
        let spawn_result = thread::Builder::new()
            .name("deltamod-game-wait".into())
            .spawn(move || {
                let success = waiter_child
                    .lock()
                    .ok()
                    .and_then(|mut slot| slot.take())
                    .and_then(|mut child| child.wait().ok())
                    .map(|status| status.success())
                    .unwrap_or(false);
                // Keep launch exclusion through all finalization work. A new
                // launch must not overlap a restoration callback.
                lifecycle.finished(success);
                if let Ok(mut state) = process.lock() {
                    if state.generation == generation {
                        state.running = false;
                    }
                }
            });
        if spawn_result.is_err() {
            let reaped = child
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
                .is_some_and(|mut child| {
                    let _ = child.kill();
                    child.wait().is_ok()
                });
            self.lifecycle.finished(false);
            if reaped {
                if let Ok(mut state) = self.process.lock() {
                    state.running = false;
                }
            }
            return Err(GameError::LaunchFailed);
        }
        Ok(LaunchDisposition::OwnedProcess)
    }

    pub(crate) fn resolve_installation(
        &self,
        store: &Map<String, Value>,
        game: &Value,
    ) -> Result<GameResolution, GameError> {
        let root = store
            .get("gamePath")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .ok_or(GameError::InstallationUnavailable)?;
        if !root.is_absolute() {
            return Err(GameError::InstallationUnavailable);
        }
        let root = fs::canonicalize(root).map_err(|_| GameError::InstallationUnavailable)?;
        if !root.is_dir() {
            return Err(GameError::InstallationUnavailable);
        }
        let definitions = platform_definitions(game)?;
        let preferred = store.get("gamePlatform").and_then(Value::as_str);
        let mut candidates = Vec::new();
        for candidate in [
            preferred,
            Some(self.config.host.as_legacy()),
            (self.config.host == HostPlatform::Linux).then_some("win32"),
        ]
        .into_iter()
        .flatten()
        {
            if !candidates.contains(&candidate)
                && definitions.contains_key(candidate)
                && (candidate == self.config.host.as_legacy()
                    || (self.config.host == HostPlatform::Linux && candidate == "win32"))
            {
                candidates.push(candidate);
            }
        }
        for platform in candidates {
            let definition = definitions.get(platform).ok_or(GameError::InvalidCatalog)?;
            if let Ok(resolution) = GameResolution::from_definition(&root, platform, definition) {
                return Ok(resolution);
            }
        }
        Err(GameError::InstallationUnavailable)
    }
}
