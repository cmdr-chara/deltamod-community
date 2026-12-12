#![forbid(unsafe_code)]

mod ancestor_pins;
mod owned_tree;
mod process;
mod secure_path;
#[cfg(windows)]
pub use ancestor_pins::{pin_mutation_ancestors, AncestorPins};
pub use owned_tree::{
    remove_owned_directory, remove_owned_file, remove_owned_leaf, remove_owned_tree,
    rename_owned_entry, rename_owned_file_replace, rename_owned_tree,
};
pub use process::{
    run_bounded, run_bounded_streaming_with_cancel_probe, run_bounded_with_cancel,
    run_bounded_with_cancel_probe, CancellationToken, OutputChunk, OutputStream, OwnedProcess,
    ProcessOutput, ProcessRegistry, StreamingProcessOutput,
};

pub use secure_path::{
    copy_relative_regular_file_to_open_file_verified, copy_relative_regular_file_verified,
    inspect_directory_identity, inspect_regular_file, inspect_regular_file_size,
    inspect_relative_regular_file, open_relative_regular_file, read_relative_regular_file,
    try_lock_relative_file, ExclusiveFileLease, SecurePathError, StablePathIdentity, VerifiedFile,
};

use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use thiserror::Error;

pub const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const EXECUTABLE_IDENTITY_ENV: &str = "__DELTAMOD_TOOLS_RUNTIME_EXECUTABLE_IDENTITY";
const EXECUTABLE_SHA256_ENV: &str = "__DELTAMOD_TOOLS_RUNTIME_EXECUTABLE_SHA256";

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("{kind} executable is unavailable for {platform}-{arch}")]
    Unsupported {
        kind: &'static str,
        platform: String,
        arch: String,
    },
    #[error("{kind} executable is not a regular, non-linked file: {path}")]
    InvalidExecutable { kind: &'static str, path: PathBuf },
    #[error("{kind} executable hash mismatch: expected {expected}, got {actual}")]
    HashMismatch {
        kind: &'static str,
        expected: String,
        actual: String,
    },
    #[error("{kind} timed out")]
    Timeout { kind: &'static str },
    #[error("{kind} execution was cancelled")]
    Cancelled { kind: &'static str },
    #[error("{kind} exceeded the aggregate stdout/stderr limit of {limit} bytes")]
    OutputOverflow { kind: &'static str, limit: usize },
    #[error("{kind} executable is not pinned to a stable identity and SHA-256 digest")]
    UnpinnedExecutable { kind: &'static str },
    #[error("{kind} installation tree failed pinned release verification: {detail}")]
    InvalidToolTree { kind: &'static str, detail: String },
    #[error("{kind} executable changed while it was being launched")]
    ExecutableChanged { kind: &'static str },
    #[error("{kind} failed to start: {source}")]
    Start {
        kind: &'static str,
        source: io::Error,
    },
    #[error("{kind} output capture failed: {source}")]
    Output {
        kind: &'static str,
        source: io::Error,
    },
    #[error("{kind} process could not be reaped: {source}")]
    Reap {
        kind: &'static str,
        source: io::Error,
    },
    #[error("{kind} process containment failed: {detail}")]
    Containment { kind: &'static str, detail: String },
    #[error("{kind} exited unsuccessfully: {status}; output: {output}")]
    Failed {
        kind: &'static str,
        status: String,
        output: String,
    },
    #[error("invalid path: {0}")]
    InvalidPath(String),
    #[error("workspace validation failed: {0}")]
    Workspace(String),
    #[error("process registry error")]
    Registry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    G3mTool,
    UndertaleModCli,
    WinUi,
    ControllerMode,
    Butler,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolPath {
    pub kind: ToolKind,
    pub path: PathBuf,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub kind: ToolKind,
    pub executable: PathBuf,
    pub argv: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: BTreeMap<OsString, OsString>,
}

fn max_executable_bytes(kind: ToolKind) -> u64 {
    match kind {
        ToolKind::Butler => 256 * 1024 * 1024,
        _ => u64::MAX,
    }
}

impl CommandSpec {
    pub fn pin_to(&mut self, tool: &ToolPath) -> Result<(), RuntimeError> {
        if self.kind != tool.kind || self.executable != tool.path {
            return Err(RuntimeError::InvalidExecutable {
                kind: self.kind.name(),
                path: self.executable.clone(),
            });
        }
        let sha256 = tool
            .sha256
            .as_deref()
            .filter(|value| valid_sha256(value))
            .ok_or(RuntimeError::UnpinnedExecutable {
                kind: self.kind.name(),
            })?;
        let inspected = inspect_regular_file(&tool.path, max_executable_bytes(tool.kind))
            .map_err(|error| executable_inspection_error(tool.kind, &tool.path, error))?;
        if !inspected.sha256().eq_ignore_ascii_case(sha256) {
            return Err(RuntimeError::HashMismatch {
                kind: self.kind.name(),
                expected: sha256.to_owned(),
                actual: inspected.sha256().to_owned(),
            });
        }
        self.env.insert(
            EXECUTABLE_IDENTITY_ENV.into(),
            inspected.identity().token().into(),
        );
        self.env.insert(EXECUTABLE_SHA256_ENV.into(), sha256.into());
        Ok(())
    }
}

fn regular_file(path: &Path, kind: &'static str) -> Result<PathBuf, RuntimeError> {
    let link = fs::symlink_metadata(path).map_err(|_| RuntimeError::InvalidExecutable {
        kind,
        path: path.to_owned(),
    })?;
    let meta = fs::metadata(path).map_err(|_| RuntimeError::InvalidExecutable {
        kind,
        path: path.to_owned(),
    })?;
    if !link.file_type().is_file()
        || link.file_type().is_symlink()
        || hard_link_count(&link) != 1
        || !meta.is_file()
    {
        return Err(RuntimeError::InvalidExecutable {
            kind,
            path: path.to_owned(),
        });
    }
    fs::canonicalize(path).map_err(|_| RuntimeError::InvalidExecutable {
        kind,
        path: path.to_owned(),
    })
}

#[cfg(unix)]
fn hard_link_count(meta: &fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::nlink(meta)
}
#[cfg(windows)]
fn hard_link_count(_: &fs::Metadata) -> u64 {
    1
}
#[cfg(not(any(unix, windows)))]
fn hard_link_count(_: &fs::Metadata) -> u64 {
    1
}

pub fn sha256_file(path: &Path) -> Result<String, RuntimeError> {
    let mut file =
        File::open(path).map_err(|_| RuntimeError::InvalidPath(path.display().to_string()))?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|_| RuntimeError::InvalidPath(path.display().to_string()))?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(hex::encode(hash.finalize()))
}

/// SHA-256 digest pinned from the checksummed upstream release artifact.
///
/// Executable pinning is intentionally independent of installer/acquisition
/// time verification so later replacement of the packaged file is rejected.
pub fn pinned_release_sha256(kind: ToolKind, platform: &str, arch: &str) -> Option<&'static str> {
    match (kind, platform, arch) {
        (ToolKind::G3mTool, "win32", "x64") => {
            Some("a3955ac19512c7d6bb98ea81525023bb96d8250cab7cee79eb10a2b5ec5a84f4")
        }
        (ToolKind::G3mTool, "linux", "x64") => {
            Some("97560ae104496f064dd10972be7ca4265a3e800789c0acc9c6453607953a9f0b")
        }
        (ToolKind::G3mTool, "darwin", "x64") => {
            Some("d848feedd6b3b29c15f2746adc00dd824790670dc4f01aab8c1682feb3fc60c1")
        }
        (ToolKind::G3mTool, "darwin", "arm64") => {
            Some("d9f7077a4cf1d10a9ffe90ced5f84f1e00c4b1d40b6f25d9428c764b5058d80b")
        }
        (ToolKind::UndertaleModCli, "win32", "x64") => {
            Some("6baf2ac5a3916b72f9c1db0d98e7e3b88a69dea15198e87e893074d3d9b8f276")
        }
        (ToolKind::UndertaleModCli, "linux", "x64") => {
            Some("255b38e95c74c9136a00bcf1f4c470ef1898eadcdfc340d092b682e58b0d22b1")
        }
        (ToolKind::UndertaleModCli, "darwin", "x64") => {
            Some("339bc9714cca09936e27a4ea73853c520487b0f2e2da3918efd8f6aef50e2890")
        }
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct PinnedToolTree {
    file_count: usize,
    sha256: &'static str,
    package_file_count: usize,
    package_sha256: &'static str,
}

fn pinned_undertale_mod_cli_tree(platform: &str, arch: &str) -> Option<PinnedToolTree> {
    match (platform, arch) {
        ("win32", "x64") => Some(PinnedToolTree {
            file_count: 359,
            sha256: "f63cb318bb9d006739627343dfc4b4cce3b9560413d3aa4483dcec667196cbab",
            package_file_count: 358,
            package_sha256: "43bc26663d790269ceb2cb3c81bdea67f4b74362d9531826802e5094126374e2",
        }),
        ("linux", "x64") => Some(PinnedToolTree {
            file_count: 359,
            sha256: "a15bf070f3abee36f674bed0b4a3403dbf1df010da2571429a04e47cc538cbf2",
            package_file_count: 358,
            package_sha256: "d3fa0d5a259b4ea39029171e4c41f1ea540742f4ded3f93d477b5b1afca6bad4",
        }),
        ("darwin", "x64") => Some(PinnedToolTree {
            file_count: 379,
            sha256: "e77c8af8cca9f12c43b85185c38b92b06c94976a18516af597a071aea8858adf",
            package_file_count: 378,
            package_sha256: "3070e37536080fb3115d4da536f05c0a2414e05a4aadf3a116fbaffead7ac421",
        }),
        _ => None,
    }
}

fn tool_tree_error(kind: ToolKind, detail: impl Into<String>) -> RuntimeError {
    RuntimeError::InvalidToolTree {
        kind: kind.name(),
        detail: detail.into(),
    }
}

fn hash_tool_tree(root: &Path) -> Result<(usize, String), RuntimeError> {
    const MAX_FILES: usize = 1_000;
    const MAX_DEPTH: usize = 8;
    const MAX_FILE_BYTES: u64 = 128 * 1024 * 1024;

    fn visit(
        root: &Path,
        current: &Path,
        relative: &Path,
        depth: usize,
        entries: &mut Vec<String>,
    ) -> Result<(), RuntimeError> {
        if depth > MAX_DEPTH {
            return Err(tool_tree_error(
                ToolKind::UndertaleModCli,
                "installation nesting exceeds the supported limit",
            ));
        }
        let mut children = fs::read_dir(current)
            .map_err(|error| tool_tree_error(ToolKind::UndertaleModCli, error.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| tool_tree_error(ToolKind::UndertaleModCli, error.to_string()))?;
        children.sort_by_key(|entry| entry.file_name());
        for child in children {
            let name = child.file_name();
            let name = name.to_str().ok_or_else(|| {
                tool_tree_error(ToolKind::UndertaleModCli, "non-Unicode entry name")
            })?;
            let child_relative = if relative.as_os_str().is_empty() {
                PathBuf::from(name)
            } else {
                relative.join(name)
            };
            let metadata = child
                .metadata()
                .map_err(|error| tool_tree_error(ToolKind::UndertaleModCli, error.to_string()))?;
            if metadata.file_type().is_symlink() {
                return Err(tool_tree_error(
                    ToolKind::UndertaleModCli,
                    format!("linked entry is forbidden: {name}"),
                ));
            }
            if metadata.is_dir() {
                visit(root, &child.path(), &child_relative, depth + 1, entries)?;
            } else if metadata.is_file() {
                if entries.len() >= MAX_FILES {
                    return Err(tool_tree_error(
                        ToolKind::UndertaleModCli,
                        "installation file count exceeds the supported limit",
                    ));
                }
                let posix_relative = child_relative
                    .components()
                    .map(|component| {
                        component
                            .as_os_str()
                            .to_str()
                            .ok_or_else(|| {
                                tool_tree_error(ToolKind::UndertaleModCli, "non-Unicode entry name")
                            })
                            .map(str::to_owned)
                    })
                    .collect::<Result<Vec<_>, _>>()?
                    .join("/");
                let inspected =
                    inspect_relative_regular_file(root, &child_relative, MAX_FILE_BYTES).map_err(
                        |error| {
                            tool_tree_error(
                                ToolKind::UndertaleModCli,
                                format!("{posix_relative}: {error}"),
                            )
                        },
                    )?;
                entries.push(format!(
                    "{posix_relative}\0{}\0{}\n",
                    inspected.size(),
                    inspected.sha256()
                ));
            } else {
                return Err(tool_tree_error(
                    ToolKind::UndertaleModCli,
                    format!("unsupported entry type: {name}"),
                ));
            }
        }
        Ok(())
    }

    let root_metadata = fs::symlink_metadata(root)
        .map_err(|error| tool_tree_error(ToolKind::UndertaleModCli, error.to_string()))?;
    if !root_metadata.is_dir() || root_metadata.file_type().is_symlink() {
        return Err(tool_tree_error(
            ToolKind::UndertaleModCli,
            "installation root is not a non-linked directory",
        ));
    }
    let mut entries = Vec::new();
    visit(root, root, Path::new(""), 0, &mut entries)?;
    let file_count = entries.len();
    let mut hash = Sha256::new();
    hash.update(entries.concat().as_bytes());
    Ok((file_count, hex::encode(hash.finalize())))
}

/// Verify an executable against its pinned release digest and, for multi-file
/// tools, the complete side-by-side installation tree.
pub fn verify_packaged_tool(
    path: &Path,
    kind: ToolKind,
    platform: &str,
    arch: &str,
) -> Result<ToolPath, RuntimeError> {
    let tool = verify_tool(path, kind, pinned_release_sha256(kind, platform, arch))?;
    if kind == ToolKind::UndertaleModCli {
        let pinned = pinned_undertale_mod_cli_tree(platform, arch)
            .ok_or_else(|| tool_tree_error(kind, "unsupported installation tree target"))?;
        let root = tool
            .path
            .parent()
            .ok_or_else(|| tool_tree_error(kind, "installation root is unavailable"))?;
        let (file_count, sha256) = hash_tool_tree(root)?;
        let matches_full = file_count == pinned.file_count && sha256 == pinned.sha256;
        let matches_package =
            file_count == pinned.package_file_count && sha256 == pinned.package_sha256;
        if !matches_full && !matches_package {
            return Err(tool_tree_error(
                kind,
                format!("tree digest/count mismatch ({file_count}, {sha256})"),
            ));
        }
    }
    Ok(tool)
}

pub fn verify_tool(
    path: &Path,
    kind: ToolKind,
    expected_sha256: Option<&str>,
) -> Result<ToolPath, RuntimeError> {
    let name = kind.name();
    let canonical = regular_file(path, name)?;
    let inspected = inspect_regular_file(&canonical, u64::MAX)
        .map_err(|error| executable_inspection_error(kind, &canonical, error))?;
    let actual = inspected.sha256().to_owned();
    if let Some(expected) = expected_sha256 {
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(RuntimeError::HashMismatch {
                kind: name,
                expected: expected.to_owned(),
                actual,
            });
        }
    }
    Ok(ToolPath {
        kind,
        path: canonical,
        sha256: Some(actual),
    })
}

impl ToolKind {
    fn name(self) -> &'static str {
        match self {
            Self::G3mTool => "G3MTool",
            Self::UndertaleModCli => "UndertaleModCli",
            Self::WinUi => "WinUI",
            Self::ControllerMode => "ControllerMode",
            Self::Butler => "butler",
        }
    }
    pub fn packaged_path(
        self,
        root: &Path,
        platform: &str,
        arch: &str,
    ) -> Result<PathBuf, RuntimeError> {
        let suffix = match (self, platform, arch) {
            (Self::G3mTool, "win32", "x64") => ["g3mtool", "win-x64", "G3MTool.exe"].as_slice(),
            (Self::G3mTool, "linux", "x64") => ["g3mtool", "linux-x64", "G3MTool"].as_slice(),
            (Self::G3mTool, "darwin", "x64") => ["g3mtool", "mac-x64", "G3MTool"].as_slice(),
            (Self::G3mTool, "darwin", "arm64") => ["g3mtool", "mac-arm64", "G3MTool"].as_slice(),
            (Self::UndertaleModCli, "win32", "x64") => {
                ["undertale-mod-tool", "win-x64", "UndertaleModCli.exe"].as_slice()
            }
            (Self::UndertaleModCli, "linux", "x64") => {
                ["undertale-mod-tool", "linux-x64", "UndertaleModCli"].as_slice()
            }
            (Self::UndertaleModCli, "darwin", "x64") => {
                ["undertale-mod-tool", "mac-x64", "UndertaleModCli"].as_slice()
            }
            (Self::WinUi, "win32", "x64") => ["winui", "win-x64", "Deltamod.WinUI.exe"].as_slice(),
            (Self::ControllerMode, "win32", _) => ["tools", "cmodeutil.exe"].as_slice(),
            _ => {
                return Err(RuntimeError::Unsupported {
                    kind: self.name(),
                    platform: platform.to_owned(),
                    arch: arch.to_owned(),
                })
            }
        };
        Ok(suffix.iter().fold(root.to_owned(), |p, part| p.join(part)))
    }
}

pub fn g3m_apply(
    tool: &ToolPath,
    game_root: &Path,
    backup: &Path,
    source: &Path,
    target_relative: &Path,
) -> CommandSpec {
    CommandSpec {
        kind: ToolKind::G3mTool,
        executable: tool.path.clone(),
        argv: vec![
            "patch".into(),
            "apply".into(),
            backup.to_owned().into(),
            source.to_owned().into(),
            target_relative.as_os_str().to_owned(),
        ],
        cwd: game_root.to_owned(),
        env: pinned_env(tool),
    }
}
pub fn g3m_merge(
    tool: &ToolPath,
    game_root: &Path,
    backup: &Path,
    sources: &[PathBuf],
    target: &Path,
) -> CommandSpec {
    let mut argv = vec!["patch".into(), "merge".into(), backup.to_owned().into()];
    argv.extend(sources.iter().cloned().map(Into::into));
    argv.extend(["-a".into(), target.to_owned().into()]);
    CommandSpec {
        kind: ToolKind::G3mTool,
        executable: tool.path.clone(),
        argv,
        cwd: game_root.to_owned(),
        env: pinned_env(tool),
    }
}
pub fn undertale_mod_cli(
    tool: &ToolPath,
    input: &Path,
    output: &Path,
    scripts: &[PathBuf],
) -> CommandSpec {
    let mut argv = vec![
        "load".into(),
        input.to_owned().into(),
        "--verbose".into(),
        "--output".into(),
        output.to_owned().into(),
        "--scripts".into(),
    ];
    argv.extend(scripts.iter().cloned().map(Into::into));
    let cwd = tool.path.parent().unwrap_or(Path::new(".")).to_owned();
    CommandSpec {
        kind: ToolKind::UndertaleModCli,
        executable: tool.path.clone(),
        argv,
        cwd,
        env: pinned_env(tool),
    }
}

pub fn winui_launch(tool: &ToolPath, data_file: &Path) -> CommandSpec {
    CommandSpec {
        kind: ToolKind::WinUi,
        executable: tool.path.clone(),
        argv: vec!["--open".into(), data_file.to_owned().into()],
        cwd: tool.path.parent().unwrap_or(Path::new(".")).to_owned(),
        env: pinned_env(tool),
    }
}

pub fn controller_mode_launch(tool: &ToolPath) -> CommandSpec {
    CommandSpec {
        kind: ToolKind::ControllerMode,
        executable: tool.path.clone(),
        argv: Vec::new(),
        cwd: tool.path.parent().unwrap_or(Path::new(".")).to_owned(),
        env: pinned_env(tool),
    }
}

pub fn scrubbed_env() -> BTreeMap<OsString, OsString> {
    let mut env = BTreeMap::new();
    for key in [
        "PATH",
        "HOME",
        "USERPROFILE",
        "TEMP",
        "TMP",
        "SystemRoot",
        "WINDIR",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
    ] {
        if let Some(value) = std::env::var_os(key) {
            env.insert(key.into(), value);
        }
    }
    env
}

fn pinned_env(tool: &ToolPath) -> BTreeMap<OsString, OsString> {
    let mut env = scrubbed_env();
    if let Some(sha256) = tool.sha256.as_deref().filter(|value| valid_sha256(value)) {
        if let Ok(inspected) = inspect_regular_file(&tool.path, u64::MAX) {
            env.insert(
                EXECUTABLE_IDENTITY_ENV.into(),
                inspected.identity().token().into(),
            );
            env.insert(EXECUTABLE_SHA256_ENV.into(), sha256.into());
        }
    }
    env
}

fn pin_command_executable(
    spec: &CommandSpec,
) -> Result<(secure_path::PinnedRegularFile, BTreeMap<OsString, OsString>), RuntimeError> {
    let mut command_env = spec.env.clone();
    let expected_identity = command_env
        .remove(std::ffi::OsStr::new(EXECUTABLE_IDENTITY_ENV))
        .and_then(|value| value.into_string().ok())
        .filter(|value| !value.is_empty())
        .ok_or(RuntimeError::UnpinnedExecutable {
            kind: spec.kind.name(),
        })?;
    let expected = command_env
        .remove(std::ffi::OsStr::new(EXECUTABLE_SHA256_ENV))
        .and_then(|value| value.into_string().ok())
        .filter(|value| valid_sha256(value))
        .ok_or(RuntimeError::UnpinnedExecutable {
            kind: spec.kind.name(),
        })?;
    let pinned =
        secure_path::pin_regular_file(&spec.executable, max_executable_bytes(spec.kind))
            .map_err(|error| executable_inspection_error(spec.kind, &spec.executable, error))?;
    let actual = pinned.verified().sha256();
    if !actual.eq_ignore_ascii_case(&expected) {
        return Err(RuntimeError::HashMismatch {
            kind: spec.kind.name(),
            expected,
            actual: actual.to_owned(),
        });
    }
    if pinned.verified().identity().token() != expected_identity {
        return Err(RuntimeError::ExecutableChanged {
            kind: spec.kind.name(),
        });
    }
    Ok((pinned, command_env))
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn executable_inspection_error(
    kind: ToolKind,
    path: &Path,
    error: SecurePathError,
) -> RuntimeError {
    if matches!(error, SecurePathError::Changed) {
        RuntimeError::ExecutableChanged { kind: kind.name() }
    } else {
        RuntimeError::InvalidExecutable {
            kind: kind.name(),
            path: path.to_owned(),
        }
    }
}

pub fn reveal_folder(path: &Path) -> CommandSpec {
    #[cfg(windows)]
    let (exe, args) = (
        OsString::from("explorer.exe"),
        vec![path.as_os_str().to_owned()],
    );
    #[cfg(target_os = "macos")]
    let (exe, args) = (OsString::from("open"), vec![path.as_os_str().to_owned()]);
    #[cfg(all(unix, not(target_os = "macos")))]
    let (exe, args) = (
        OsString::from("xdg-open"),
        vec![path.as_os_str().to_owned()],
    );
    CommandSpec {
        kind: ToolKind::WinUi,
        executable: PathBuf::from(exe),
        argv: args,
        cwd: path.to_owned(),
        env: scrubbed_env(),
    }
}

pub mod legacy {
    use super::*;
    pub type LegacyResult<T> = Result<T, String>;
    pub fn map<T>(result: Result<T, RuntimeError>) -> LegacyResult<T> {
        result.map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn g3m_argv_is_exact() {
        let t = ToolPath {
            kind: ToolKind::G3mTool,
            path: PathBuf::from("G3MTool"),
            sha256: None,
        };
        let s = g3m_apply(
            &t,
            Path::new("game"),
            Path::new("backup"),
            Path::new("source"),
            Path::new("data.win"),
        );
        assert_eq!(
            s.argv,
            vec!["patch", "apply", "backup", "source", "data.win"]
        );
        assert_eq!(s.cwd, PathBuf::from("game"));
    }
    #[test]
    fn cli_argv_is_exact() {
        let t = ToolPath {
            kind: ToolKind::UndertaleModCli,
            path: PathBuf::from("tools/UndertaleModCli"),
            sha256: None,
        };
        let s = undertale_mod_cli(
            &t,
            Path::new("in"),
            Path::new("out"),
            &[PathBuf::from("a.csx")],
        );
        assert_eq!(
            s.argv,
            vec![
                "load",
                "in",
                "--verbose",
                "--output",
                "out",
                "--scripts",
                "a.csx"
            ]
        );
    }
    #[test]
    fn butler_pinning_keeps_the_executable_size_bound() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("butler");
        let file = File::create(&executable).unwrap();
        file.set_len(256 * 1024 * 1024 + 1).unwrap();
        drop(file);
        let mut spec = CommandSpec {
            kind: ToolKind::Butler,
            executable: executable.clone(),
            argv: Vec::new(),
            cwd: directory.path().to_owned(),
            env: BTreeMap::new(),
        };
        let error = spec
            .pin_to(&ToolPath {
                kind: ToolKind::Butler,
                path: executable,
                sha256: Some("0".repeat(64)),
            })
            .unwrap_err();
        assert!(matches!(
            error,
            RuntimeError::InvalidExecutable { kind: "butler", .. }
        ));
    }

    #[test]
    fn environment_is_scrubbed() {
        let e = scrubbed_env();
        assert!(!e.contains_key(std::ffi::OsStr::new("SECRET")));
    }

    #[test]
    fn pinned_release_checksums_match_the_provenance_manifests() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let g3m = fs::read_to_string(root.join("tools/G3MTool.provenance.json")).unwrap();
        let utmt = fs::read_to_string(root.join("tools/UndertaleModTool.provenance.json")).unwrap();
        for (platform, arch) in [
            ("win32", "x64"),
            ("linux", "x64"),
            ("darwin", "x64"),
            ("darwin", "arm64"),
        ] {
            if let Some(digest) = pinned_release_sha256(ToolKind::G3mTool, platform, arch) {
                assert!(g3m.contains(digest));
            }
        }
        for (platform, arch) in [("win32", "x64"), ("linux", "x64"), ("darwin", "x64")] {
            let digest = pinned_release_sha256(ToolKind::UndertaleModCli, platform, arch).unwrap();
            assert!(utmt.contains(digest));
            let tree = pinned_undertale_mod_cli_tree(platform, arch).unwrap();
            assert!(utmt.contains(tree.sha256));
            assert!(utmt.contains(tree.package_sha256));
        }
        assert!(pinned_release_sha256(ToolKind::UndertaleModCli, "darwin", "arm64").is_none());
    }

    #[test]
    fn linux_undertale_mod_cli_tree_matches_the_pinned_release() {
        if (std::env::consts::OS, std::env::consts::ARCH) != ("linux", "x86_64") {
            return;
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let executable = root.join("tools/undertale-mod-tool/linux-x64/UndertaleModCli");
        if !executable.exists() {
            return;
        }
        verify_packaged_tool(&executable, ToolKind::UndertaleModCli, "linux", "x64").unwrap();
    }

    #[test]
    fn incomplete_undertale_mod_cli_tree_is_rejected_after_executable_verification() {
        if (std::env::consts::OS, std::env::consts::ARCH) != ("linux", "x86_64") {
            return;
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let executable = root.join("tools/undertale-mod-tool/linux-x64/UndertaleModCli");
        if !executable.exists() {
            return;
        }
        let temporary = tempfile::tempdir().unwrap();
        let incomplete = temporary.path().join("UndertaleModCli");
        fs::copy(&executable, &incomplete).unwrap();

        let error = verify_packaged_tool(&incomplete, ToolKind::UndertaleModCli, "linux", "x64")
            .unwrap_err();
        assert!(matches!(error, RuntimeError::InvalidToolTree { .. }));
    }

    #[test]
    fn controller_mode_is_windows_only_and_has_no_arguments() {
        let path = ToolKind::ControllerMode
            .packaged_path(Path::new("resources"), "win32", "x64")
            .unwrap();
        assert_eq!(path, PathBuf::from("resources/tools/cmodeutil.exe"));
        assert!(ToolKind::ControllerMode
            .packaged_path(Path::new("resources"), "linux", "x64")
            .is_err());
        let tool = ToolPath {
            kind: ToolKind::ControllerMode,
            path,
            sha256: None,
        };
        assert!(controller_mode_launch(&tool).argv.is_empty());
    }
}
