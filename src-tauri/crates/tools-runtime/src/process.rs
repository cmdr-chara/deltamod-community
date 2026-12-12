use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutput {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    pub timed_out: bool,
}

#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

struct ManagedProcess {
    kind: &'static str,
    child: Mutex<Child>,
    reaped: AtomicBool,
    #[cfg(windows)]
    job: Mutex<Option<fence_windows::KillOnCloseJob>>,
}

impl ManagedProcess {
    fn try_wait(&self) -> Result<Option<ExitStatus>, RuntimeError> {
        self.child
            .lock()
            .map_err(|_| RuntimeError::Registry)?
            .try_wait()
            .map_err(|source| RuntimeError::Reap {
                kind: self.kind,
                source,
            })
    }

    fn terminate_and_reap(&self) -> Result<(), RuntimeError> {
        if self.reaped.load(Ordering::Acquire) {
            return Ok(());
        }

        let mut child = self.child.lock().map_err(|_| RuntimeError::Registry)?;
        if self.reaped.load(Ordering::Acquire) {
            return Ok(());
        }

        #[cfg(unix)]
        let mut containment_error = None;
        #[cfg(not(unix))]
        let containment_error: Option<String> = None;
        #[cfg(windows)]
        {
            let job = self.job.lock().map_err(|_| RuntimeError::Registry)?.take();
            drop(job);
        }
        #[cfg(unix)]
        {
            if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
                if let Err(error) =
                    rustix::process::kill_process_group(pid, rustix::process::Signal::KILL)
                {
                    // A short-lived Darwin parent can exit between the run loop and killpg().
                    // If that leaves a zombie or a reused foreign PGID, BSD killpg reports EPERM.
                    // Only tolerate EPERM after try_wait proves our parent already exited;
                    // EPERM while the parent is live remains a hard containment failure.
                    #[cfg(target_os = "macos")]
                    let stale_darwin_group = if error == rustix::io::Errno::PERM {
                        child
                            .try_wait()
                            .map_err(|source| RuntimeError::Reap {
                                kind: self.kind,
                                source,
                            })?
                            .is_some()
                    } else {
                        false
                    };
                    #[cfg(not(target_os = "macos"))]
                    let stale_darwin_group = false;
                    if error != rustix::io::Errno::SRCH && !stale_darwin_group {
                        containment_error = Some(error.to_string());
                    }
                }
            }
        }
        let _ = child.kill();
        child.wait().map_err(|source| RuntimeError::Reap {
            kind: self.kind,
            source,
        })?;

        #[cfg(unix)]
        if containment_error.is_none() {
            if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
                let mut group_gone = false;
                for _ in 0..1_000 {
                    match rustix::process::test_kill_process_group(pid) {
                        Err(rustix::io::Errno::SRCH) => {
                            group_gone = true;
                            break;
                        }
                        Ok(()) => thread::sleep(Duration::from_millis(1)),
                        #[cfg(target_os = "macos")]
                        Err(rustix::io::Errno::PERM) => break,
                        Err(error) => {
                            containment_error = Some(error.to_string());
                            break;
                        }
                    }
                }
                // Darwin can keep killed, orphaned descendants visible as zombies until launchd
                // reaps them. After a successful process-group SIGKILL, a post-reap signal-0
                // probe may instead observe a lingering zombie or a reused PGID and return EPERM.
                // The successful SIGKILL above is the containment boundary on Darwin.
                #[cfg(target_os = "macos")]
                let _ = group_gone;
                #[cfg(not(target_os = "macos"))]
                if containment_error.is_none() && !group_gone {
                    containment_error =
                        Some("process group remained live after termination".into());
                }
            }
        }

        if let Some(detail) = containment_error {
            return Err(RuntimeError::Containment {
                kind: self.kind,
                detail,
            });
        }
        self.reaped.store(true, Ordering::Release);
        Ok(())
    }
}

pub struct OwnedProcess {
    id: u64,
    process: Arc<ManagedProcess>,
    registry: ProcessRegistry,
}
impl OwnedProcess {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn take_stdout(&self) -> Result<Option<ChildStdout>, RuntimeError> {
        self.process
            .child
            .lock()
            .map_err(|_| RuntimeError::Registry)
            .map(|mut child| child.stdout.take())
    }

    pub fn terminate(self) -> Result<(), RuntimeError> {
        self.process.terminate_and_reap()
    }
}
impl Drop for OwnedProcess {
    fn drop(&mut self) {
        let _ = self.process.terminate_and_reap();
        if let Ok(mut processes) = self.registry.inner.lock() {
            processes.remove(&self.id);
        }
    }
}

#[derive(Clone, Default)]
pub struct ProcessRegistry {
    inner: Arc<Mutex<BTreeMap<u64, Arc<ManagedProcess>>>>,
}
impl ProcessRegistry {
    pub fn spawn(&self, spec: &CommandSpec) -> Result<OwnedProcess, RuntimeError> {
        self.spawn_with_output(spec, true, true)
    }

    pub fn spawn_silent(&self, spec: &CommandSpec) -> Result<OwnedProcess, RuntimeError> {
        self.spawn_with_output(spec, false, false)
    }

    pub fn spawn_stdout_only(&self, spec: &CommandSpec) -> Result<OwnedProcess, RuntimeError> {
        self.spawn_with_output(spec, true, false)
    }

    fn spawn_with_output(
        &self,
        spec: &CommandSpec,
        capture_stdout: bool,
        capture_stderr: bool,
    ) -> Result<OwnedProcess, RuntimeError> {
        let (executable, command_env) = pin_command_executable(spec)?;
        #[cfg(windows)]
        let executable_identity = executable.verified().clone();
        let launch_path = executable
            .launch_path(&spec.executable)
            .map_err(|error| executable_inspection_error(spec.kind, &spec.executable, error))?;
        #[cfg(windows)]
        drop(executable);
        #[cfg(not(windows))]
        let mut executable = executable;
        let mut command = Command::new(launch_path);
        command.args(&spec.argv).current_dir(&spec.cwd).env_clear();
        for (k, v) in &command_env {
            command.env(k, v);
        }
        command.stdin(Stdio::null());
        if capture_stdout {
            command.stdout(Stdio::piped());
        } else {
            command.stdout(Stdio::null());
        }
        if capture_stderr {
            command.stderr(Stdio::piped());
        } else {
            command.stderr(Stdio::null());
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        let job =
            fence_windows::KillOnCloseJob::new().map_err(|error| RuntimeError::Containment {
                kind: spec.kind.name(),
                detail: error.to_string(),
            })?;
        let child = command.spawn().map_err(|source| RuntimeError::Start {
            kind: spec.kind.name(),
            source,
        })?;
        #[cfg(windows)]
        let mut child = child;
        #[cfg(windows)]
        if let Err(error) = job.assign(&child) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(RuntimeError::Containment {
                kind: spec.kind.name(),
                detail: error.to_string(),
            });
        }
        let id = u64::from(child.id());
        let process = Arc::new(ManagedProcess {
            kind: spec.kind.name(),
            child: Mutex::new(child),
            reaped: AtomicBool::new(false),
            #[cfg(windows)]
            job: Mutex::new(Some(job)),
        });
        #[cfg(windows)]
        let executable_verification =
            inspect_regular_file(&spec.executable, max_executable_bytes(spec.kind)).and_then(
                |current| {
                    if current == executable_identity {
                        Ok(())
                    } else {
                        Err(SecurePathError::Changed)
                    }
                },
            );
        #[cfg(not(windows))]
        let executable_verification = executable.verify_unchanged(max_executable_bytes(spec.kind));
        if let Err(error) = executable_verification {
            let launch_error = executable_inspection_error(spec.kind, &spec.executable, error);
            process.terminate_and_reap()?;
            return Err(launch_error);
        }
        let mut processes = match self.inner.lock() {
            Ok(processes) => processes,
            Err(_) => {
                process.terminate_and_reap()?;
                return Err(RuntimeError::Registry);
            }
        };
        processes.insert(id, Arc::clone(&process));
        drop(processes);
        Ok(OwnedProcess {
            id,
            process,
            registry: self.clone(),
        })
    }
    pub fn terminate_all(&self) {
        let processes = if let Ok(mut registry) = self.inner.lock() {
            let processes = registry.values().cloned().collect::<Vec<_>>();
            registry.clear();
            processes
        } else {
            Vec::new()
        };
        for process in processes {
            let _ = process.terminate_and_reap();
        }
    }
}

pub fn run_bounded(
    spec: &CommandSpec,
    timeout: Duration,
    max_output: usize,
) -> Result<ProcessOutput, RuntimeError> {
    run_bounded_with_cancel_probe(spec, timeout, max_output, || false)
}

pub fn run_bounded_with_cancel(
    spec: &CommandSpec,
    timeout: Duration,
    max_output: usize,
    cancellation: &CancellationToken,
) -> Result<ProcessOutput, RuntimeError> {
    run_bounded_with_cancel_probe(spec, timeout, max_output, || cancellation.is_cancelled())
}

pub fn run_bounded_with_cancel_probe(
    spec: &CommandSpec,
    timeout: Duration,
    max_output: usize,
    mut cancellation_requested: impl FnMut() -> bool,
) -> Result<ProcessOutput, RuntimeError> {
    if cancellation_requested() {
        return Err(RuntimeError::Cancelled {
            kind: spec.kind.name(),
        });
    }
    let registry = ProcessRegistry::default();
    let owned = registry.spawn(spec)?;
    let (stdout_pipe, stderr_pipe) = {
        let mut child = owned
            .process
            .child
            .lock()
            .map_err(|_| RuntimeError::Registry)?;
        (child.stdout.take(), child.stderr.take())
    };
    let output_state = Arc::new(OutputState::new(max_output));
    let stdout_state = Arc::clone(&output_state);
    let stdout_thread = thread::Builder::new()
        .name("tools-runtime-stdout".into())
        .spawn(move || {
            stdout_pipe
                .map(|pipe| read_bounded(pipe, &stdout_state))
                .transpose()
        })
        .map_err(|source| RuntimeError::Output {
            kind: spec.kind.name(),
            source,
        })?;
    let stderr_state = Arc::clone(&output_state);
    let stderr_thread = match thread::Builder::new()
        .name("tools-runtime-stderr".into())
        .spawn(move || {
            stderr_pipe
                .map(|pipe| read_bounded(pipe, &stderr_state))
                .transpose()
        }) {
        Ok(handle) => handle,
        Err(source) => {
            let reap_result = owned.process.terminate_and_reap();
            let stdout_result = join_output(stdout_thread, spec.kind.name());
            reap_result?;
            stdout_result?;
            return Err(RuntimeError::Output {
                kind: spec.kind.name(),
                source,
            });
        }
    };
    let start = Instant::now();
    let outcome = loop {
        if cancellation_requested() {
            break RunOutcome::Stopped(StopReason::Cancelled);
        }
        if output_state.overflowed.load(Ordering::Acquire) {
            break RunOutcome::Stopped(StopReason::OutputOverflow);
        }
        if output_state.read_failed.load(Ordering::Acquire) {
            break RunOutcome::Stopped(StopReason::OutputRead);
        }
        if start.elapsed() >= timeout {
            break RunOutcome::Stopped(StopReason::Timeout);
        }
        match owned.process.try_wait() {
            Ok(Some(status)) => break RunOutcome::Completed(status),
            Ok(None) => {}
            Err(error) => break RunOutcome::Failed(error),
        }
        thread::sleep(Duration::from_millis(5));
    };

    let reap_result = owned.process.terminate_and_reap();
    let output_result = join_outputs(stdout_thread, stderr_thread, spec.kind.name());
    reap_result?;
    let (stdout, stderr) = output_result?;

    if output_state.overflowed.load(Ordering::Acquire) {
        return Err(RuntimeError::OutputOverflow {
            kind: spec.kind.name(),
            limit: max_output,
        });
    }

    match outcome {
        RunOutcome::Completed(status) => Ok(ProcessOutput {
            status,
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
            truncated: false,
            timed_out: false,
        }),
        RunOutcome::Stopped(reason) => Err(reason.error(spec.kind.name(), max_output)),
        RunOutcome::Failed(error) => Err(error),
    }
}

struct OutputState {
    remaining: Mutex<usize>,
    overflowed: AtomicBool,
    read_failed: AtomicBool,
}

impl OutputState {
    fn new(limit: usize) -> Self {
        Self {
            remaining: Mutex::new(limit),
            overflowed: AtomicBool::new(false),
            read_failed: AtomicBool::new(false),
        }
    }
}

enum RunOutcome {
    Completed(ExitStatus),
    Stopped(StopReason),
    Failed(RuntimeError),
}

enum StopReason {
    Cancelled,
    Timeout,
    OutputOverflow,
    OutputRead,
}

impl StopReason {
    fn error(self, kind: &'static str, limit: usize) -> RuntimeError {
        match self {
            Self::Cancelled => RuntimeError::Cancelled { kind },
            Self::Timeout => RuntimeError::Timeout { kind },
            Self::OutputOverflow => RuntimeError::OutputOverflow { kind, limit },
            Self::OutputRead => RuntimeError::Registry,
        }
    }
}

fn read_bounded(mut reader: impl Read, state: &OutputState) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let amount = match reader.read(&mut buffer) {
            Ok(amount) => amount,
            Err(error) => {
                state.read_failed.store(true, Ordering::Release);
                return Err(error);
            }
        };
        if amount == 0 {
            break;
        }
        let kept = {
            let mut remaining = state
                .remaining
                .lock()
                .map_err(|_| io::Error::other("output budget lock poisoned"))?;
            let kept = amount.min(*remaining);
            *remaining -= kept;
            kept
        };
        bytes.extend_from_slice(&buffer[..kept]);
        if kept != amount {
            state.overflowed.store(true, Ordering::Release);
        }
    }
    Ok(bytes)
}

fn join_outputs(
    stdout: thread::JoinHandle<io::Result<Option<Vec<u8>>>>,
    stderr: thread::JoinHandle<io::Result<Option<Vec<u8>>>>,
    kind: &'static str,
) -> Result<(Vec<u8>, Vec<u8>), RuntimeError> {
    let stdout = join_output(stdout, kind);
    let stderr = join_output(stderr, kind);
    Ok((stdout?, stderr?))
}

fn join_output(
    handle: thread::JoinHandle<io::Result<Option<Vec<u8>>>>,
    kind: &'static str,
) -> Result<Vec<u8>, RuntimeError> {
    handle
        .join()
        .map_err(|_| RuntimeError::Registry)?
        .map_err(|source| RuntimeError::Output { kind, source })
        .map(|value| value.unwrap_or_default())
}
