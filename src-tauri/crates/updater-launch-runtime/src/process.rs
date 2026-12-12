use super::*;

pub trait ChildProcess: Send {
    fn wait(&mut self) -> io::Result<ExitStatus>;
    fn kill(&mut self) -> io::Result<()>;
}
pub trait ProcessSpawner: Send + Sync {
    fn spawn(&self, spec: &LaunchSpec) -> Result<Box<dyn ChildProcess>, LaunchError>;
}
#[derive(Default)]
pub struct SystemProcessSpawner;
pub(crate) struct SystemChild(pub(crate) Child);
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
pub(crate) fn opened_bundle(spec: &LaunchSpec) -> Option<PathBuf> {
    if spec.platform != Platform::Macos || spec.executable != Path::new("/usr/bin/open") {
        return None;
    }
    let bundle = PathBuf::from(spec.args.last()?);
    Some(fs::canonicalize(&bundle).unwrap_or(bundle))
}

/// `open -W` returns when the process it started exits, but GameMaker games
/// such as DELTARUNE start a new runner process to switch chapters. The game is
/// over only once no process from its bundle remains.
pub(crate) struct BundleChild {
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

pub(crate) fn bundle_process_running(executables: &Path) -> io::Result<bool> {
    let output = Command::new("/bin/ps").args(["-axo", "comm="]).output()?;
    if !output.status.success() {
        return Err(io::Error::other("ps failed"));
    }
    Ok(running_from(
        &String::from_utf8_lossy(&output.stdout),
        executables,
    ))
}

pub(crate) fn running_from(process_list: &str, executables: &Path) -> bool {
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
