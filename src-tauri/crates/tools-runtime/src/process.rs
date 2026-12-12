use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutput {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    pub timed_out: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputChunk {
    pub stream: OutputStream,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamingProcessOutput {
    pub status: ExitStatus,
    pub chunks: Vec<OutputChunk>,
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
    cancellation_requested: impl FnMut() -> bool,
) -> Result<ProcessOutput, RuntimeError> {
    let output =
        run_bounded_streaming_with_cancel_probe(spec, timeout, max_output, cancellation_requested)?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    for chunk in output.chunks {
        match chunk.stream {
            OutputStream::Stdout => stdout.extend_from_slice(&chunk.bytes),
            OutputStream::Stderr => stderr.extend_from_slice(&chunk.bytes),
        }
    }
    Ok(ProcessOutput {
        status: output.status,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        truncated: false,
        timed_out: false,
    })
}

pub fn run_bounded_streaming_with_cancel_probe(
    spec: &CommandSpec,
    timeout: Duration,
    max_output: usize,
    mut cancellation_requested: impl FnMut() -> bool,
) -> Result<StreamingProcessOutput, RuntimeError> {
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
    let chunk_log = Arc::new(Mutex::new(Vec::new()));
    #[cfg(unix)]
    let reader_threads = {
        // One poller drains both pipes in kernel-arrival order, mirroring how
        // the Node event loop interleaves 'data' events from the two streams.
        let mut pipes: Vec<(OutputStream, Box<dyn PipeStream>)> = Vec::new();
        if let Some(pipe) = stdout_pipe {
            pipes.push((OutputStream::Stdout, Box::new(pipe)));
        }
        if let Some(pipe) = stderr_pipe {
            pipes.push((OutputStream::Stderr, Box::new(pipe)));
        }
        let poller_state = Arc::clone(&output_state);
        let poller_log = Arc::clone(&chunk_log);
        vec![thread::Builder::new()
            .name("tools-runtime-output".into())
            .spawn(move || read_streams_polled(pipes, &poller_state, &poller_log).map(Some))
            .map_err(|source| RuntimeError::Output {
                kind: spec.kind.name(),
                source,
            })?]
    };
    #[cfg(not(unix))]
    let reader_threads = {
        // Windows pipes cannot be polled with the unix primitive; two reader
        // threads approximate emission order through scheduling instead.
        let stdout_state = Arc::clone(&output_state);
        let stdout_log = Arc::clone(&chunk_log);
        let stdout_thread = thread::Builder::new()
            .name("tools-runtime-stdout".into())
            .spawn(move || {
                stdout_pipe
                    .map(|pipe| {
                        read_streaming(pipe, &stdout_state, OutputStream::Stdout, &stdout_log)
                    })
                    .transpose()
            })
            .map_err(|source| RuntimeError::Output {
                kind: spec.kind.name(),
                source,
            })?;
        let stderr_state = Arc::clone(&output_state);
        let stderr_log = Arc::clone(&chunk_log);
        let stderr_thread = match thread::Builder::new()
            .name("tools-runtime-stderr".into())
            .spawn(move || {
                stderr_pipe
                    .map(|pipe| {
                        read_streaming(pipe, &stderr_state, OutputStream::Stderr, &stderr_log)
                    })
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
        vec![stdout_thread, stderr_thread]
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
    let mut output_result: Result<(), RuntimeError> = Ok(());
    for handle in reader_threads {
        let joined = join_output(handle, spec.kind.name());
        if output_result.is_ok() {
            output_result = joined.map(|_| ());
        }
    }
    reap_result?;
    output_result?;

    if output_state.overflowed.load(Ordering::Acquire) {
        return Err(RuntimeError::OutputOverflow {
            kind: spec.kind.name(),
            limit: max_output,
        });
    }

    match outcome {
        RunOutcome::Completed(status) => {
            let chunks = chunk_log
                .lock()
                .map_err(|_| RuntimeError::Registry)?
                .clone();
            Ok(StreamingProcessOutput { status, chunks })
        }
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

#[cfg(unix)]
trait PipeStream: Read + std::os::fd::AsFd + Send {}
#[cfg(unix)]
impl<T: Read + std::os::fd::AsFd + Send> PipeStream for T {}

#[cfg(unix)]
fn read_streams_polled(
    pipes: Vec<(OutputStream, Box<dyn PipeStream>)>,
    state: &OutputState,
    log: &Mutex<Vec<OutputChunk>>,
) -> io::Result<()> {
    use rustix::event::{poll, PollFd, PollFlags};

    let mut pipes = pipes;
    let mut buffer = [0u8; 8192];
    while !pipes.is_empty() {
        let mut ready = Vec::new();
        {
            let mut pollfds: Vec<PollFd<'_>> = pipes
                .iter()
                .map(|(_, pipe)| PollFd::new(pipe, PollFlags::IN))
                .collect();
            match poll(&mut pollfds, None) {
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => continue,
                Err(error) => {
                    state.read_failed.store(true, Ordering::Release);
                    return Err(error.into());
                }
            }
            for (index, pollfd) in pollfds.iter().enumerate() {
                if pollfd
                    .revents()
                    .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)
                {
                    ready.push(index);
                }
            }
        }
        let mut eof = Vec::new();
        for index in ready {
            let amount = match pipes[index].1.read(&mut buffer) {
                Ok(0) => {
                    eof.push(index);
                    continue;
                }
                Ok(amount) => amount,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    state.read_failed.store(true, Ordering::Release);
                    return Err(error);
                }
            };
            let kept = {
                let mut remaining = state
                    .remaining
                    .lock()
                    .map_err(|_| io::Error::other("output budget lock poisoned"))?;
                let kept = amount.min(*remaining);
                *remaining -= kept;
                kept
            };
            if kept > 0 {
                let stream = pipes[index].0;
                log.lock()
                    .map_err(|_| io::Error::other("output chunk lock poisoned"))?
                    .push(OutputChunk {
                        stream,
                        bytes: buffer[..kept].to_vec(),
                    });
            }
            if kept != amount {
                state.overflowed.store(true, Ordering::Release);
            }
        }
        for index in eof.into_iter().rev() {
            pipes.remove(index);
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn read_streaming(
    mut reader: impl Read,
    state: &OutputState,
    stream: OutputStream,
    log: &Mutex<Vec<OutputChunk>>,
) -> io::Result<()> {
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
        if kept > 0 {
            log.lock()
                .map_err(|_| io::Error::other("output chunk lock poisoned"))?
                .push(OutputChunk {
                    stream,
                    bytes: buffer[..kept].to_vec(),
                });
        }
        if kept != amount {
            state.overflowed.store(true, Ordering::Release);
        }
    }
    Ok(())
}

fn join_output<T: Default>(
    handle: thread::JoinHandle<io::Result<Option<T>>>,
    kind: &'static str,
) -> Result<T, RuntimeError> {
    handle
        .join()
        .map_err(|_| RuntimeError::Registry)?
        .map_err(|source| RuntimeError::Output { kind, source })
        .map(|value| value.unwrap_or_default())
}
