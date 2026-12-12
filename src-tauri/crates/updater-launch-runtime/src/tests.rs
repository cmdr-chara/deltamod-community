use super::*;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
struct FakeChild {
    waited: bool,
}
impl ChildProcess for FakeChild {
    fn wait(&mut self) -> io::Result<ExitStatus> {
        self.waited = true;
        Err(io::Error::other("fake wait"))
    }
    fn kill(&mut self) -> io::Result<()> {
        Ok(())
    }
}
struct FakeSpawner;
impl ProcessSpawner for FakeSpawner {
    fn spawn(&self, spec: &LaunchSpec) -> Result<Box<dyn ChildProcess>, LaunchError> {
        assert_eq!(spec.args, vec!["--safe", "two words"]);
        assert!(spec.cwd.is_absolute());
        assert!(!spec.env.contains_key("API_KEY"));
        Ok(Box::new(FakeChild { waited: false }))
    }
}
#[test]
fn launch_preserves_argv_cwd_and_filters_secrets() {
    let cwd = std::env::temp_dir().join("game");
    let executable = cwd.join("run");
    let spec = LaunchSpec::new(Platform::Linux, executable, cwd)
        .unwrap()
        .arg("--safe")
        .arg("two words")
        .env("VISIBLE", "yes")
        .unwrap();
    let spec = spec.env("API_KEY", "nope");
    assert!(spec.is_err());
    let cwd = std::env::temp_dir().join("game");
    let executable = cwd.join("run");
    let child = launch(
        LaunchSpec::new(Platform::Linux, executable, cwd)
            .unwrap()
            .arg("--safe")
            .arg("two words")
            .env("VISIBLE", "yes")
            .unwrap(),
        &FakeSpawner,
    )
    .unwrap();
    assert!(child.is_running());
}
#[test]
fn finalize_hooks_are_idempotent() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut child = OwnedChild::new(Box::new(FakeChild { waited: false }));
    let c = calls.clone();
    child.on_finalize(move || {
        c.fetch_add(1, Ordering::SeqCst);
    });
    child.finalize();
    child.finalize();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
#[test]
fn process_errors_are_owned_and_returned() {
    let child = OwnedChild::new(Box::new(FakeChild { waited: false }));
    assert!(matches!(child.wait(), Err(LaunchError::Io(_))));
}
#[test]
fn steam_uri_is_strict() {
    assert_eq!(
        SteamUri::parse("steam://run/123").unwrap().as_str(),
        "steam://run/123"
    );
    for invalid in [
        "steam://run/123?x=y",
        "steam://run/123/args",
        "steam://run/+1",
        "steam://run/4294967296",
        "steam://run/１２３",
    ] {
        assert!(SteamUri::parse(invalid).is_err());
    }
    assert!(SteamUri::parse("steam://run/0").is_err());
    assert!(SteamUri::parse("steam://run/12#x").is_err());
}
#[test]
fn lifecycle_transitions_are_guarded() {
    let mut state = AppState::new();
    state.transition(AppLifecycle::Ready).unwrap();
    state.transition(AppLifecycle::Launching).unwrap();
    assert!(state.transition(AppLifecycle::Ready).is_err());
}

struct TestRoot(PathBuf);
static NEXT_GAME_FIXTURE: AtomicUsize = AtomicUsize::new(0);

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn game_fixture() -> (TestRoot, GameRuntimeConfig) {
    let root = env::temp_dir().join(format!(
        "deltamod-game-runtime-{}-{}",
        std::process::id(),
        NEXT_GAME_FIXTURE.fetch_add(1, Ordering::Relaxed)
    ));
    let games = root.join("games");
    let install = root.join("install");
    fs::create_dir_all(&games).unwrap();
    fs::create_dir_all(&install).unwrap();
    fs::write(install.join("GAME.exe"), b"fixture").unwrap();
    fs::write(install.join("data.win"), b"fixture").unwrap();
    fs::write(
            games.join("fixture.json"),
            br#"{"name":"Fixture","author":"Test","id":"test.game","gamebanana":{"id":7},"exeName":"GAME.exe","availableFeatures":[]}"#,
        )
        .unwrap();
    let store = root.join("store.json");
    fs::write(
        &store,
        serde_json::to_vec(&json!({
            "gamePid": "test.game",
            "gamePath": install,
            "gamePlatform": "win32",
            "isSteam": false
        }))
        .unwrap(),
    )
    .unwrap();
    (
        TestRoot(root),
        GameRuntimeConfig::new(games, store, HostPlatform::Win32),
    )
}

#[derive(Default)]
struct CaptureSpawner(Mutex<Vec<LaunchSpec>>);
impl ProcessSpawner for CaptureSpawner {
    fn spawn(&self, spec: &LaunchSpec) -> Result<Box<dyn ChildProcess>, LaunchError> {
        self.0.lock().unwrap().push(spec.clone());
        Ok(Box::new(SlowChild))
    }
}
struct SlowChild;
impl ChildProcess for SlowChild {
    fn wait(&mut self) -> io::Result<ExitStatus> {
        thread::sleep(Duration::from_millis(50));
        Err(io::Error::other("fixture exit"))
    }
    fn kill(&mut self) -> io::Result<()> {
        Ok(())
    }
}
struct RejectSteam;
impl SteamOpener for RejectSteam {
    fn open(&self, _: &SteamUri) -> Result<(), SteamError> {
        Err(SteamError::InvalidUri)
    }
}

#[test]
fn game_query_channels_preserve_legacy_shapes() {
    let (_root, config) = game_fixture();
    let runtime = GameRuntime::new(config);
    let games = runtime.dispatch("getAvailableGames", &[]).unwrap().unwrap();
    assert_eq!(games[0]["id"], "test.game");
    assert_eq!(games[0]["gamebanana"]["id"], 7);
    assert_eq!(
        runtime
            .dispatch("getGameInfo", &[json!("test.game")])
            .unwrap(),
        Some(games[0].clone())
    );
    assert_eq!(
        runtime
            .dispatch("getGameInfo", &[json!("missing")])
            .unwrap(),
        Some(Value::Null)
    );
    assert_eq!(
        runtime.dispatch("getCurrentGameInfo", &[]).unwrap(),
        Some(games[0].clone())
    );
    assert_eq!(
        runtime.dispatch("loadedDeltarune", &[]).unwrap(),
        Some(json!({"loaded": true, "path": "test.game"}))
    );
}

#[test]
fn start_game_uses_exact_executable_argv_and_cwd_and_is_reaped() {
    let (_root, config) = game_fixture();
    let spawner = Arc::new(CaptureSpawner::default());
    let runtime = GameRuntime::with_adapters(
        config.clone(),
        spawner.clone(),
        Arc::new(RejectSteam),
        Arc::new(NoopGameLifecycle),
    );
    assert_eq!(
        runtime.dispatch("startGame", &[json!("ignored")]).unwrap(),
        Some(json!(true))
    );
    let specs = spawner.0.lock().unwrap();
    let cwd = fs::canonicalize(config.store_path.parent().unwrap().join("install")).unwrap();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].platform, Platform::Windows);
    assert_eq!(specs[0].args, Vec::<String>::new());
    assert_eq!(specs[0].cwd, cwd);
    assert_eq!(specs[0].executable, cwd.join("GAME.exe"));
    drop(specs);
    for _ in 0..20 {
        if !runtime.is_running() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!runtime.is_running());
}

#[test]
fn bounded_noop_and_unsupported_channels_are_explicit() {
    let (_root, config) = game_fixture();
    let runtime = GameRuntime::new(config);
    assert_eq!(
        runtime
            .dispatch("executeArgumentCmd", &[json!("ignored")])
            .unwrap(),
        Some(Value::Null)
    );
    assert_eq!(
        runtime.dispatch("startGameVanilla", &[]),
        Err(GameError::UnsupportedChannel)
    );
    assert_eq!(runtime.dispatch("not-a-game-channel", &[]).unwrap(), None);
}

#[test]
fn inherited_environment_is_an_allowlist() {
    assert!(allowed_inherited_key("PATH"));
    assert!(allowed_inherited_key("LC_ALL"));
    assert!(!allowed_inherited_key("AWS_ACCESS_KEY_ID"));
    assert!(!allowed_inherited_key("RANDOM_APPLICATION_SETTING"));
}
#[derive(Default)]
struct CaptureSteam(Mutex<Vec<String>>);
impl SteamOpener for CaptureSteam {
    fn open(&self, uri: &SteamUri) -> Result<(), SteamError> {
        self.0.lock().unwrap().push(uri.as_str().to_owned());
        Ok(())
    }
}

#[test]
fn steam_handoff_uses_steam_not_wine_or_open_on_all_hosts() {
    for host in [
        HostPlatform::Win32,
        HostPlatform::Linux,
        HostPlatform::Darwin,
    ] {
        let (root, mut config) = game_fixture();
        config.host = host;
        fs::create_dir(root.0.join("install/Game.app")).unwrap();
        let mut game: Value =
            serde_json::from_slice(&fs::read(config.games_dir.join("fixture.json")).unwrap())
                .unwrap();
        game["platforms"] = json!({"darwin": {"executable": "GAME.exe", "dataFiles": ["data.win"], "bundle": "Game.app"}});
        fs::write(
            config.games_dir.join("fixture.json"),
            serde_json::to_vec(&game).unwrap(),
        )
        .unwrap();
        let mut store: Value =
            serde_json::from_slice(&fs::read(&config.store_path).unwrap()).unwrap();
        store["isSteam"] = json!(true);
        store["steamAppId"] = json!(391540);
        fs::write(&config.store_path, serde_json::to_vec(&store).unwrap()).unwrap();
        let steam = Arc::new(CaptureSteam::default());
        let spawner = Arc::new(CaptureSpawner::default());
        let runtime = GameRuntime::with_adapters(
            config.clone(),
            spawner.clone(),
            steam.clone(),
            Arc::new(NoopGameLifecycle),
        );
        assert_eq!(runtime.launch_game(), Ok(LaunchDisposition::SteamHandoff));
        assert_eq!(*steam.0.lock().unwrap(), ["steam://rungameid/391540"]);
        assert!(spawner.0.lock().unwrap().is_empty());
        assert!(runtime.is_running());
        assert_eq!(runtime.launch_game(), Err(GameError::AlreadyRunning));
        let runtime = GameRuntime::with_adapters(
            config.clone(),
            spawner.clone(),
            steam.clone(),
            Arc::new(NoopGameLifecycle),
        );
        store["steamAppId"] = json!("391540/--inject");
        fs::write(&config.store_path, serde_json::to_vec(&store).unwrap()).unwrap();
        assert_eq!(runtime.launch_game(), Err(GameError::InvalidSteamAppId));
        assert_eq!(steam.0.lock().unwrap().len(), 1);
    }
}

#[test]
fn launch_exclusion_lasts_until_finalization_returns() {
    struct BlockingLifecycle {
        entered: std::sync::mpsc::Sender<()>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl GameLifecycle for BlockingLifecycle {
        fn finished(&self, _: bool) {
            self.entered.send(()).unwrap();
            let _ = self
                .release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(3));
        }
    }
    let (_root, config) = game_fixture();
    let (entered, receiver) = std::sync::mpsc::channel();
    let (release, waiter) = std::sync::mpsc::channel();
    let runtime = GameRuntime::with_adapters(
        config,
        Arc::new(CaptureSpawner::default()),
        Arc::new(RejectSteam),
        Arc::new(BlockingLifecycle {
            entered,
            release: Mutex::new(waiter),
        }),
    );
    runtime.launch_game().unwrap();
    receiver.recv_timeout(Duration::from_secs(3)).unwrap();
    assert!(runtime.is_running());
    assert_eq!(runtime.launch_game(), Err(GameError::AlreadyRunning));
    release.send(()).unwrap();
    for _ in 0..100 {
        if !runtime.is_running() {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("launch exclusion was not released after finalization");
}

#[cfg(unix)]
#[test]
fn non_unicode_environment_is_skipped_without_panicking() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let invalid = OsString::from_vec(vec![0xff]);
    let values = vec![
        (invalid.clone(), "ignored".into()),
        ("HOME".into(), invalid),
        ("PATH".into(), "/usr/bin".into()),
        ("NEXUS_TOKEN".into(), "secret".into()),
    ];
    assert_eq!(
        filtered_inherited_environment(values),
        BTreeMap::from([("PATH".into(), "/usr/bin".into())])
    );
}

#[test]
fn catalog_limits_fail_closed() {
    let (_root, config) = game_fixture();
    let runtime = GameRuntime::new(config.clone());
    fs::write(
        config.games_dir.join("oversized.json"),
        vec![b' '; MAX_JSON_BYTES as usize + 1],
    )
    .unwrap();
    assert_eq!(runtime.catalog(), Err(GameError::InvalidCatalog));
    fs::remove_file(config.games_dir.join("oversized.json")).unwrap();
    for index in 0..MAX_CATALOG_FILES {
        fs::write(config.games_dir.join(format!("{index}.json")), b"{}").unwrap();
    }
    assert_eq!(runtime.catalog(), Err(GameError::CatalogLimit));
}
#[test]
fn reservation_excludes_launches_until_patcher_finalization() {
    let (_root, config) = game_fixture();
    let runtime = GameRuntime::with_adapters(
        config,
        Arc::new(CaptureSpawner::default()),
        Arc::new(RejectSteam),
        Arc::new(NoopGameLifecycle),
    );
    let mut reserved = runtime.reserve_launch().unwrap();
    assert!(matches!(
        runtime.reserve_launch(),
        Err(GameError::AlreadyRunning)
    ));
    assert_eq!(runtime.launch_game(), Err(GameError::AlreadyRunning));
    assert_eq!(reserved.launch(), Ok(LaunchDisposition::OwnedProcess));
    assert_eq!(reserved.launch(), Err(GameError::AlreadyRunning));
    for _ in 0..100 {
        if !runtime.is_running() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!runtime.is_running());
    // The child exited, but restoration is not finished until the lease drops.
    assert!(matches!(
        runtime.reserve_launch(),
        Err(GameError::AlreadyRunning)
    ));
    drop(reserved);
    assert!(runtime.reserve_launch().is_ok());
}

#[test]
fn mac_launch_requests_a_new_instance_of_the_exact_bundle() {
    let root = PathBuf::from(if cfg!(windows) { "C:/Games" } else { "/Games" });
    let bundle = root.join("Game With Spaces.app");
    let resolution = GameResolution {
        root: root.clone(),
        platform: "darwin".into(),
        executable: bundle.join("Contents/MacOS/runner"),
        bundle: Some(bundle.clone()),
    };
    let spec = resolution.launch_spec(HostPlatform::Darwin).unwrap();
    assert_eq!(spec.executable, PathBuf::from("/usr/bin/open"));
    assert_eq!(spec.args, vec!["-n", "-W", bundle.to_str().unwrap()]);
    assert_eq!(spec.cwd, root);
}
