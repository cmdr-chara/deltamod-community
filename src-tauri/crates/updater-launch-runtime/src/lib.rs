#![forbid(unsafe_code)]

use serde_json::{json, Map, Value};
use std::{
    collections::BTreeMap,
    env, fmt, fs, io,
    io::Read,
    path::{Component, Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const MAX_CATALOG_FILES: usize = 128;
const MAX_JSON_BYTES: u64 = 1024 * 1024;

pub mod steam_discovery;
#[cfg(feature = "tauri-adapter")]
pub mod update_download;
pub mod updater;
pub use updater::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Platform {
    Windows,
    Linux,
    Macos,
    Wine,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LaunchSpec {
    pub platform: Platform,
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
}

impl LaunchSpec {
    pub fn new(
        platform: Platform,
        executable: impl Into<PathBuf>,
        cwd: impl Into<PathBuf>,
    ) -> Result<Self, LaunchError> {
        let executable = executable.into();
        let cwd = cwd.into();
        if executable.as_os_str().is_empty() || cwd.as_os_str().is_empty() {
            return Err(LaunchError::InvalidSpec("executable and cwd are required"));
        }
        if !cwd.is_absolute() {
            return Err(LaunchError::InvalidSpec("cwd must be absolute"));
        }
        Ok(Self {
            platform,
            executable,
            args: Vec::new(),
            cwd,
            env: BTreeMap::new(),
        })
    }
    pub fn arg(mut self, value: impl Into<String>) -> Self {
        self.args.push(value.into());
        self
    }
    pub fn env(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Self, LaunchError> {
        let key = key.into();
        if !valid_env_key(&key) || is_secret_key(&key) {
            return Err(LaunchError::SecretEnvironment(key));
        }
        self.env.insert(key, value.into());
        Ok(self)
    }
    pub fn command(&self) -> Command {
        let mut command = if self.platform == Platform::Wine {
            let mut command = Command::new("wine");
            command.arg(&self.executable);
            command
        } else {
            Command::new(&self.executable)
        };
        command.args(&self.args).current_dir(&self.cwd).env_clear();
        for (key, value) in inherited_non_secret_environment() {
            command.env(key, value);
        }
        for (key, value) in sanitized_environment(&self.env) {
            command.env(key, value);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        command
    }
}

mod environment;
mod launch;
mod resolution;

#[cfg(test)]
use environment::{allowed_inherited_key, filtered_inherited_environment};
pub use environment::{inherited_non_secret_environment, sanitized_environment};
use environment::{is_secret_key, valid_env_key};
use resolution::*;

pub trait ChildProcess: Send {
    fn wait(&mut self) -> io::Result<ExitStatus>;
    fn kill(&mut self) -> io::Result<()>;
}
pub trait ProcessSpawner: Send + Sync {
    fn spawn(&self, spec: &LaunchSpec) -> Result<Box<dyn ChildProcess>, LaunchError>;
}
#[derive(Default)]
pub struct SystemProcessSpawner;
struct SystemChild(Child);
impl ChildProcess for SystemChild {
    fn wait(&mut self) -> io::Result<ExitStatus> {
        self.0.wait()
    }
    fn kill(&mut self) -> io::Result<()> {
        self.0.kill()
    }
}
impl ProcessSpawner for SystemProcessSpawner {
    fn spawn(&self, spec: &LaunchSpec) -> Result<Box<dyn ChildProcess>, LaunchError> {
        let child = SystemChild(spec.command().spawn().map_err(LaunchError::Io)?);
        match opened_bundle(spec) {
            Some(bundle) => Ok(Box::new(BundleChild {
                opener: child,
                bundle,
            })),
            None => Ok(Box::new(child)),
        }
    }
}

/// The app bundle passed to `open -W`, when this spec launches one.
fn opened_bundle(spec: &LaunchSpec) -> Option<PathBuf> {
    if spec.platform != Platform::Macos || spec.executable != Path::new("/usr/bin/open") {
        return None;
    }
    let bundle = PathBuf::from(spec.args.last()?);
    Some(fs::canonicalize(&bundle).unwrap_or(bundle))
}

/// `open -W` returns when the process it started exits, but GameMaker games
/// such as DELTARUNE start a new runner process to switch chapters. The game is
/// over only once no process from its bundle remains.
struct BundleChild {
    opener: SystemChild,
    bundle: PathBuf,
}

/// How long the bundle must stay without processes before the game counts as
/// closed; covers the gap while a chapter's runner replaces the previous one.
const BUNDLE_EXIT_GRACE: Duration = Duration::from_secs(5);
const BUNDLE_POLL_INTERVAL: Duration = Duration::from_millis(500);

impl ChildProcess for BundleChild {
    fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.opener.wait()?;
        let executables = self.bundle.join("Contents/MacOS");
        let mut idle_since = Instant::now();
        while idle_since.elapsed() < BUNDLE_EXIT_GRACE {
            thread::sleep(BUNDLE_POLL_INTERVAL);
            if bundle_process_running(&executables)? {
                idle_since = Instant::now();
            }
        }
        Ok(status)
    }
    fn kill(&mut self) -> io::Result<()> {
        self.opener.kill()
    }
}

fn bundle_process_running(executables: &Path) -> io::Result<bool> {
    let output = Command::new("/bin/ps").args(["-axo", "comm="]).output()?;
    if !output.status.success() {
        return Err(io::Error::other("ps failed"));
    }
    Ok(running_from(
        &String::from_utf8_lossy(&output.stdout),
        executables,
    ))
}

fn running_from(process_list: &str, executables: &Path) -> bool {
    process_list
        .lines()
        .map(|line| Path::new(line.trim()))
        .any(|command| command.parent() == Some(executables))
}

pub struct OwnedChild {
    child: Option<Box<dyn ChildProcess>>,
    hooks: Vec<Box<dyn FnOnce() + Send>>,
}
impl OwnedChild {
    pub fn new(child: Box<dyn ChildProcess>) -> Self {
        Self {
            child: Some(child),
            hooks: Vec::new(),
        }
    }
    pub fn on_finalize(&mut self, hook: impl FnOnce() + Send + 'static) {
        self.hooks.push(Box::new(hook));
    }
    pub fn wait(mut self) -> Result<ExitStatus, LaunchError> {
        let result = self
            .child
            .as_mut()
            .expect("owned child exists")
            .wait()
            .map_err(LaunchError::Io);
        self.finalize();
        result
    }
    pub fn kill(&mut self) -> Result<(), LaunchError> {
        self.child
            .as_mut()
            .ok_or(LaunchError::AlreadyFinalized)?
            .kill()
            .map_err(LaunchError::Io)
    }
    pub fn finalize(&mut self) {
        if self.child.take().is_some() {
            for hook in self.hooks.drain(..) {
                hook();
            }
        }
    }
    pub fn is_running(&self) -> bool {
        self.child.is_some()
    }
}
impl Drop for OwnedChild {
    fn drop(&mut self) {
        self.finalize();
    }
}

pub fn launch(spec: LaunchSpec, spawner: &dyn ProcessSpawner) -> Result<OwnedChild, LaunchError> {
    Ok(OwnedChild::new(spawner.spawn(&spec)?))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SteamUri(String);
impl SteamUri {
    pub fn run(app_id: u32) -> Result<Self, SteamError> {
        if app_id == 0 {
            Err(SteamError::InvalidUri)
        } else {
            Ok(Self(format!("steam://run/{app_id}")))
        }
    }
    pub fn parse(raw: impl Into<String>) -> Result<Self, SteamError> {
        let raw = raw.into();
        let rest = raw
            .strip_prefix("steam://run/")
            .or_else(|| raw.strip_prefix("steam://rungameid/"))
            .ok_or(SteamError::InvalidUri)?;
        if rest.is_empty()
            || rest.len() > 10
            || !rest.bytes().all(|c| c.is_ascii_digit())
            || rest.parse::<u32>().ok().filter(|n| *n > 0).is_none()
        {
            return Err(SteamError::InvalidUri);
        }
        Ok(Self(raw))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
pub trait SteamOpener {
    fn open(&self, uri: &SteamUri) -> Result<(), SteamError>;
}
pub struct SystemSteamOpener;
impl SteamOpener for SystemSteamOpener {
    fn open(&self, uri: &SteamUri) -> Result<(), SteamError> {
        let mut command = if cfg!(target_os = "windows") {
            let mut c = Command::new("explorer.exe");
            c.arg(uri.as_str());
            c
        } else if cfg!(target_os = "macos") {
            let mut c = Command::new("open");
            c.arg(uri.as_str());
            c
        } else {
            let mut c = Command::new("xdg-open");
            c.arg(uri.as_str());
            c
        };
        let status = command
            .status()
            .map_err(|e| SteamError::Io(e.to_string()))?;
        // Explorer can return a nonzero code after handing off a URI. Unix
        // openers have meaningful exit codes and must not hide failed launches.
        if !cfg!(target_os = "windows") && !status.success() {
            return Err(SteamError::Io("Steam URI opener failed".into()));
        }
        Ok(())
    }
}

/// Host platform names intentionally match Node's `process.platform` values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostPlatform {
    Win32,
    Linux,
    Darwin,
}

impl HostPlatform {
    pub fn current() -> Result<Self, GameError> {
        match env::consts::OS {
            "windows" => Ok(Self::Win32),
            "linux" => Ok(Self::Linux),
            "macos" => Ok(Self::Darwin),
            _ => Err(GameError::UnsupportedPlatform),
        }
    }

    fn as_legacy(self) -> &'static str {
        match self {
            Self::Win32 => "win32",
            Self::Linux => "linux",
            Self::Darwin => "darwin",
        }
    }
}

#[derive(Clone, Debug)]
pub struct GameRuntimeConfig {
    pub games_dir: PathBuf,
    pub store_path: PathBuf,
    pub host: HostPlatform,
}

impl GameRuntimeConfig {
    pub fn new(
        games_dir: impl Into<PathBuf>,
        store_path: impl Into<PathBuf>,
        host: HostPlatform,
    ) -> Self {
        Self {
            games_dir: games_dir.into(),
            store_path: store_path.into(),
            host,
        }
    }
}

/// The OS opener is not the Steam game's process. Callers must leave the
/// verified patch generation installed on handoff and recover it on next startup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LaunchDisposition {
    OwnedProcess,
    SteamHandoff,
}

/// Excludes competing launches before a patcher starts mutating the game.
/// Dropping an unlaunched reservation releases it, including cancelled staging.
pub struct LaunchReservation<'a> {
    runtime: &'a GameRuntime,
    generation: u64,
    launched: bool,
}
impl LaunchReservation<'_> {
    pub fn launch(&mut self) -> Result<LaunchDisposition, GameError> {
        if self.launched {
            return Err(GameError::AlreadyRunning);
        }
        // A failed observer setup can leave an owned process alive. This lease
        // is single-use even when launch reports an error.
        self.launched = true;
        self.runtime.launch_reserved()
    }
}
impl Drop for LaunchReservation<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.runtime.process.lock() {
            if state.generation == self.generation {
                state.reserved = false;
            }
        }
    }
}

pub trait GameLifecycle: Send + Sync {
    fn launched(&self) {}
    fn finished(&self, _success: bool) {}
    fn steam_launched(&self) {}
}

#[derive(Default)]
pub struct NoopGameLifecycle;
impl GameLifecycle for NoopGameLifecycle {}

#[derive(Default)]
struct ProcessState {
    running: bool,
    reserved: bool,
    generation: u64,
}

/// Tauri-independent implementation of the legacy game query and launch channels.
///
/// A launch is reaped on a dedicated thread. The lifecycle callback is the host's
/// boundary for restoring patched files and restoring window/controller state.
pub struct GameRuntime {
    config: GameRuntimeConfig,
    spawner: Arc<dyn ProcessSpawner>,
    steam: Arc<dyn SteamOpener + Send + Sync>,
    lifecycle: Arc<dyn GameLifecycle>,
    process: Arc<Mutex<ProcessState>>,
}

impl GameRuntime {
    pub fn new(config: GameRuntimeConfig) -> Self {
        Self::with_adapters(
            config,
            Arc::new(SystemProcessSpawner),
            Arc::new(SystemSteamOpener),
            Arc::new(NoopGameLifecycle),
        )
    }

    pub fn with_adapters(
        config: GameRuntimeConfig,
        spawner: Arc<dyn ProcessSpawner>,
        steam: Arc<dyn SteamOpener + Send + Sync>,
        lifecycle: Arc<dyn GameLifecycle>,
    ) -> Self {
        Self {
            config,
            spawner,
            steam,
            lifecycle,
            process: Arc::new(Mutex::new(ProcessState::default())),
        }
    }

    /// Returns `Ok(None)` for channels owned by another dispatcher.
    pub fn dispatch(&self, channel: &str, data: &[Value]) -> Result<Option<Value>, GameError> {
        match channel {
            "getAvailableGames" => Ok(Some(Value::Array(self.catalog()?))),
            "getGameInfo" => {
                let value = match data.first().and_then(Value::as_str) {
                    Some(id) => self.game_by_id(id)?.unwrap_or(Value::Null),
                    None => Value::Null,
                };
                Ok(Some(value))
            }
            "getCurrentGameInfo" => {
                let store = self.store()?;
                let value = store
                    .get("gamePid")
                    .and_then(Value::as_str)
                    .map(|id| self.game_by_id(id))
                    .transpose()?
                    .flatten()
                    .unwrap_or(Value::Null);
                Ok(Some(value))
            }
            "loadedDeltarune" => Ok(Some(self.loaded_deltarune())),
            "startGame" => {
                self.launch_game()?;
                Ok(Some(json!(true)))
            }
            // Electron has no such handler. Do not silently give it startGame semantics.
            "startGameVanilla" => Err(GameError::UnsupportedChannel),
            // The Electron handler is deliberately a no-op and resolves undefined.
            "executeArgumentCmd" => Ok(Some(Value::Null)),
            _ => Ok(None),
        }
    }

    pub fn is_running(&self) -> bool {
        self.process
            .lock()
            .map(|state| state.running)
            .unwrap_or(false)
    }

    fn catalog(&self) -> Result<Vec<Value>, GameError> {
        let mut entries = fs::read_dir(&self.config.games_dir)
            .map_err(|_| GameError::CatalogUnavailable)?
            .take(MAX_CATALOG_FILES + 1)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| GameError::CatalogUnavailable)?;
        if entries.len() > MAX_CATALOG_FILES {
            return Err(GameError::CatalogLimit);
        }
        entries.sort_by_key(|entry| entry.file_name());
        entries
            .into_iter()
            .map(|entry| read_bounded_json_file(&entry.path(), GameError::InvalidCatalog))
            .collect()
    }

    fn game_by_id(&self, id: &str) -> Result<Option<Value>, GameError> {
        if id.is_empty() || id.len() > 256 || id.chars().any(char::is_control) {
            return Ok(None);
        }
        Ok(self
            .catalog()?
            .into_iter()
            .find(|game| game.get("id").and_then(Value::as_str) == Some(id)))
    }

    fn store(&self) -> Result<Map<String, Value>, GameError> {
        if !self.config.store_path.is_file() {
            return Ok(Map::new());
        }
        read_bounded_json_file(&self.config.store_path, GameError::InvalidStore)?
            .as_object()
            .cloned()
            .ok_or(GameError::InvalidStore)
    }

    fn loaded_deltarune(&self) -> Value {
        let result = (|| {
            let store = self.store()?;
            let id = store
                .get("gamePid")
                .and_then(Value::as_str)
                .ok_or(GameError::InstallationUnavailable)?;
            let game = self
                .game_by_id(id)?
                .ok_or(GameError::InstallationUnavailable)?;
            self.resolve_installation(&store, &game)?;
            Ok::<_, GameError>(id.to_owned())
        })();
        match result {
            Ok(id) => json!({"loaded": true, "path": id}),
            Err(_) => json!({"loaded": false, "path": ""}),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GameError {
    UnsupportedChannel,
    UnsupportedPlatform,
    CatalogUnavailable,
    CatalogLimit,
    InvalidCatalog,
    InvalidStore,
    InstallationUnavailable,
    InvalidSteamAppId,
    ConfiguredLauncherUnsupported,
    AlreadyRunning,
    RuntimeUnavailable,
    LaunchFailed,
}

impl fmt::Display for GameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let code = match self {
            Self::UnsupportedChannel => "GAME_CHANNEL_UNSUPPORTED",
            Self::UnsupportedPlatform => "GAME_PLATFORM_UNSUPPORTED",
            Self::CatalogUnavailable => "GAME_CATALOG_UNAVAILABLE",
            Self::CatalogLimit => "GAME_CATALOG_LIMIT",
            Self::InvalidCatalog => "GAME_CATALOG_INVALID",
            Self::InvalidStore => "GAME_STORE_INVALID",
            Self::InstallationUnavailable => "GAME_INSTALLATION_UNAVAILABLE",
            Self::InvalidSteamAppId => "GAME_STEAM_APP_ID_INVALID",
            Self::ConfiguredLauncherUnsupported => "GAME_CONFIGURED_LAUNCHER_UNSUPPORTED",
            Self::AlreadyRunning => "GAME_ALREADY_RUNNING",
            Self::RuntimeUnavailable => "GAME_RUNTIME_UNAVAILABLE",
            Self::LaunchFailed => "GAME_LAUNCH_FAILED",
        };
        f.write_str(code)
    }
}

impl std::error::Error for GameError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AppLifecycle {
    Starting,
    Ready,
    Launching,
    Running,
    ShuttingDown,
    Stopped,
    Failed,
}
#[derive(Debug)]
pub struct AppState {
    state: AppLifecycle,
}
impl AppState {
    pub fn new() -> Self {
        Self {
            state: AppLifecycle::Starting,
        }
    }
    pub fn state(&self) -> AppLifecycle {
        self.state
    }
    pub fn transition(&mut self, next: AppLifecycle) -> Result<(), StateError> {
        let valid = matches!(
            (self.state, next),
            (
                AppLifecycle::Starting,
                AppLifecycle::Ready | AppLifecycle::Failed
            ) | (
                AppLifecycle::Ready,
                AppLifecycle::Launching | AppLifecycle::ShuttingDown | AppLifecycle::Failed
            ) | (
                AppLifecycle::Launching,
                AppLifecycle::Running | AppLifecycle::Failed
            ) | (
                AppLifecycle::Running,
                AppLifecycle::ShuttingDown | AppLifecycle::Failed
            ) | (
                AppLifecycle::ShuttingDown,
                AppLifecycle::Stopped | AppLifecycle::Failed
            )
        );
        if valid {
            self.state = next;
            Ok(())
        } else {
            Err(StateError::InvalidTransition {
                from: self.state,
                to: next,
            })
        }
    }
}
impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
pub enum LaunchError {
    InvalidSpec(&'static str),
    SecretEnvironment(String),
    AlreadyFinalized,
    Io(io::Error),
}
impl fmt::Display for LaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for LaunchError {}
#[derive(Debug, Eq, PartialEq)]
pub enum SteamError {
    InvalidUri,
    Io(String),
}
impl fmt::Display for SteamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for SteamError {}
#[derive(Debug, Eq, PartialEq)]
pub enum StateError {
    InvalidTransition {
        from: AppLifecycle,
        to: AppLifecycle,
    },
}
#[cfg(test)]
mod bundle_wait_tests;
#[cfg(test)]
mod tests;
