use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
};
use thiserror::Error;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StablePathIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    generation_seconds: i64,
    #[cfg(unix)]
    generation_nanoseconds: i64,
    #[cfg(windows)]
    volume_serial: u64,
    #[cfg(windows)]
    file_id: [u8; 16],
    #[cfg(not(any(unix, windows)))]
    unavailable: (),
}

impl StablePathIdentity {
    pub(crate) fn token(&self) -> String {
        #[cfg(unix)]
        {
            format!(
                "{:016x}:{:016x}:{:016x}:{:016x}",
                self.device, self.inode, self.generation_seconds, self.generation_nanoseconds
            )
        }
        #[cfg(windows)]
        {
            format!("{:016x}:{}", self.volume_serial, hex::encode(self.file_id))
        }
        #[cfg(not(any(unix, windows)))]
        {
            String::new()
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedFile {
    identity: StablePathIdentity,
    size: u64,
    sha256: String,
}

impl VerifiedFile {
    pub const fn identity(&self) -> &StablePathIdentity {
        &self.identity
    }

    pub const fn size(&self) -> u64 {
        self.size
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }
}

#[derive(Debug, Error)]
pub enum SecurePathError {
    #[error("Secure path inspection is unavailable on this platform.")]
    Unsupported,
    #[error("The path is not an ordinary single-link object.")]
    Unsafe,
    #[error("The path identity changed during inspection.")]
    Changed,
    #[error("The file exceeds the configured size limit.")]
    TooLarge,
    #[error("Secure path I/O failed.")]
    Io(#[source] io::Error),
}

impl From<io::Error> for SecurePathError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub fn inspect_directory_identity(path: &Path) -> Result<StablePathIdentity, SecurePathError> {
    inspect_directory_identity_impl(path)
}

pub fn inspect_regular_file(path: &Path, max_bytes: u64) -> Result<VerifiedFile, SecurePathError> {
    hash_opened(open_regular(path, max_bytes)?, max_bytes)
}

/// Hash a bounded file without following any component below the caller-owned root.
pub fn inspect_relative_regular_file(
    root: &Path,
    relative: &Path,
    max_bytes: u64,
) -> Result<VerifiedFile, SecurePathError> {
    hash_opened(open_relative_regular(root, relative, max_bytes)?, max_bytes)
}

/// Validate a regular file's identity and link count without reading its body.
/// Use hash-bearing inspection when file content, rather than shape, is trusted.
pub fn inspect_regular_file_size(path: &Path, max_bytes: u64) -> Result<u64, SecurePathError> {
    let opened = open_regular(path, max_bytes)?;
    opened.verify()?;
    Ok(opened.size)
}

/// Read a bounded, ordinary single-link file through no-follow directory handles.
/// Both its identity and length must still match when the read completes.
pub fn read_relative_regular_file(
    root: &Path,
    relative: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, SecurePathError> {
    let mut opened = open_relative_regular(root, relative, max_bytes)?;
    let mut bytes = Vec::new();
    Read::by_ref(&mut opened.file)
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(SecurePathError::TooLarge);
    }
    opened.verify()?;
    if bytes.len() as u64 != opened.size {
        return Err(SecurePathError::Changed);
    }
    Ok(bytes)
}

/// Holds a kernel file lock. The persistent lock file must never be unlinked:
/// removing it would allow a second process to lock a different inode.
pub struct ExclusiveFileLease {
    opened: OpenedRegular,
}

impl ExclusiveFileLease {
    pub fn verify(&self) -> Result<(), SecurePathError> {
        self.opened.verify()
    }
}

/// Open a bounded, ordinary single-link file without following any component
/// below the caller-owned root. The returned descriptor pins the validated inode.
pub fn open_relative_regular_file(
    root: &Path,
    relative: &Path,
    max_bytes: u64,
) -> Result<File, SecurePathError> {
    Ok(open_relative_regular(root, relative, max_bytes)?.file)
}

pub fn try_lock_relative_file(
    root: &Path,
    relative: &Path,
) -> Result<ExclusiveFileLease, SecurePathError> {
    let opened = open_relative_regular(root, relative, 0)?;
    opened.file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => SecurePathError::Io(io::Error::new(
            io::ErrorKind::WouldBlock,
            "another filesystem operation is active",
        )),
        std::fs::TryLockError::Error(error) => SecurePathError::Io(error),
    })?;
    opened.verify()?;
    Ok(ExclusiveFileLease { opened })
}

pub(crate) struct PinnedRegularFile {
    #[cfg_attr(windows, allow(dead_code))]
    opened: OpenedRegular,
    verified: VerifiedFile,
}

pub(crate) fn pin_regular_file(
    path: &Path,
    max_bytes: u64,
) -> Result<PinnedRegularFile, SecurePathError> {
    let mut opened = open_regular(path, max_bytes)?;
    let verified = hash_opened_ref(&mut opened, max_bytes)?;
    Ok(PinnedRegularFile { opened, verified })
}

impl PinnedRegularFile {
    pub(crate) const fn verified(&self) -> &VerifiedFile {
        &self.verified
    }

    #[cfg(not(windows))]
    pub(crate) fn verify_unchanged(&mut self, max_bytes: u64) -> Result<(), SecurePathError> {
        let current = hash_opened_ref(&mut self.opened, max_bytes)?;
        if current != self.verified {
            return Err(SecurePathError::Changed);
        }
        Ok(())
    }

    pub(crate) fn launch_path(&self, _original: &Path) -> Result<PathBuf, SecurePathError> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd as _;

            let path = PathBuf::from(format!("/proc/self/fd/{}", self.opened.file.as_raw_fd()));
            fs::metadata(&path)?;
            Ok(path)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Ok(_original.to_owned())
        }
    }
}

pub fn copy_relative_regular_file_verified(
    trusted_root: &Path,
    relative_source: &Path,
    destination: &Path,
    max_bytes: u64,
) -> Result<VerifiedFile, SecurePathError> {
    let mut source = open_relative_regular(trusted_root, relative_source, max_bytes)?;
    source.verify()?;
    let mut output_options = OpenOptions::new();
    output_options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        output_options.mode(source.mode & 0o777);
    }
    let mut output = output_options.open(destination)?;
    let mut digest = Sha256::new();
    let mut copied = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = source.file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        copied = copied
            .checked_add(read as u64)
            .filter(|value| *value <= max_bytes)
            .ok_or(SecurePathError::TooLarge)?;
        output.write_all(&buffer[..read])?;
        digest.update(&buffer[..read]);
    }
    output.flush()?;
    output.sync_all()?;
    source.verify()?;
    if copied != source.size {
        return Err(SecurePathError::Changed);
    }
    drop(output);
    let copied_file = inspect_regular_file(destination, max_bytes)?;
    if copied_file.size != copied || copied_file.sha256 != hex::encode(digest.finalize()) {
        return Err(SecurePathError::Changed);
    }
    Ok(copied_file)
}

/// Copies a no-follow, single-link source into a caller-owned newly-created
/// destination handle. This lets capability-based mutation roots create the
/// destination without reopening it by pathname.
pub fn copy_relative_regular_file_to_open_file_verified(
    trusted_root: &Path,
    relative_source: &Path,
    destination: &mut File,
    max_bytes: u64,
) -> Result<(u64, String), SecurePathError> {
    let mut source = open_relative_regular(trusted_root, relative_source, max_bytes)?;
    source.verify()?;
    let mut digest = Sha256::new();
    let mut copied = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = source.file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        copied = copied
            .checked_add(read as u64)
            .filter(|value| *value <= max_bytes)
            .ok_or(SecurePathError::TooLarge)?;
        destination.write_all(&buffer[..read])?;
        digest.update(&buffer[..read]);
    }
    destination.flush()?;
    destination.sync_all()?;
    source.verify()?;
    if copied != source.size {
        return Err(SecurePathError::Changed);
    }
    Ok((copied, hex::encode(digest.finalize())))
}

pub(super) fn checked_relative_names(relative: &Path) -> Result<Vec<OsString>, SecurePathError> {
    if relative.as_os_str().is_empty() || relative.is_absolute() {
        return Err(SecurePathError::Unsafe);
    }
    let names = relative
        .components()
        .map(|component| match component {
            Component::Normal(name) if !name.is_empty() => Ok(name.to_owned()),
            _ => Err(SecurePathError::Unsafe),
        })
        .collect::<Result<Vec<_>, _>>()?;
    if names.is_empty() {
        return Err(SecurePathError::Unsafe);
    }
    Ok(names)
}

fn hash_opened(mut opened: OpenedRegular, max_bytes: u64) -> Result<VerifiedFile, SecurePathError> {
    hash_opened_ref(&mut opened, max_bytes)
}

fn hash_opened_ref(
    opened: &mut OpenedRegular,
    max_bytes: u64,
) -> Result<VerifiedFile, SecurePathError> {
    opened.verify()?;
    opened.file.seek(SeekFrom::Start(0))?;
    let mut digest = Sha256::new();
    let mut total = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = opened.file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        total = total
            .checked_add(read as u64)
            .filter(|value| *value <= max_bytes)
            .ok_or(SecurePathError::TooLarge)?;
        digest.update(&buffer[..read]);
    }
    opened.verify()?;
    if total != opened.size {
        return Err(SecurePathError::Changed);
    }
    Ok(VerifiedFile {
        identity: opened.identity.clone(),
        size: total,
        sha256: hex::encode(digest.finalize()),
    })
}

struct OpenedRegular {
    file: File,
    identity: StablePathIdentity,
    size: u64,
    #[cfg(unix)]
    mode: u32,
    #[cfg(unix)]
    path: PathBuf,
    #[cfg(windows)]
    node: fence_windows::NodeHandle,
}

impl OpenedRegular {
    fn verify(&self) -> Result<(), SecurePathError> {
        verify_opened(self)
    }
}

#[cfg(unix)]
fn unix_regular_identity(metadata: &fs::Metadata) -> StablePathIdentity {
    use std::os::unix::fs::MetadataExt as _;
    let (generation_seconds, generation_nanoseconds) = unix_file_generation(metadata);

    StablePathIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
        generation_seconds,
        generation_nanoseconds,
    }
}

#[cfg(target_os = "macos")]
fn unix_file_generation(metadata: &fs::Metadata) -> (i64, i64) {
    use std::os::macos::fs::MetadataExt as _;

    (metadata.st_birthtime(), metadata.st_birthtime_nsec())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn unix_file_generation(metadata: &fs::Metadata) -> (i64, i64) {
    use std::os::unix::fs::MetadataExt as _;

    (metadata.ctime(), metadata.ctime_nsec())
}

#[cfg(unix)]
fn open_regular(path: &Path, max_bytes: u64) -> Result<OpenedRegular, SecurePathError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path.file_name().ok_or(SecurePathError::Unsafe)?;
    open_relative_regular(parent, Path::new(name), max_bytes)
}

#[cfg(unix)]
fn open_relative_regular(
    trusted_root: &Path,
    relative: &Path,
    max_bytes: u64,
) -> Result<OpenedRegular, SecurePathError> {
    use std::os::unix::fs::MetadataExt as _;

    let names = checked_relative_names(relative)?;
    let root = rustix::fs::open(
        trusted_root,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::DIRECTORY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(unix_error)?;
    let mut directory = File::from(root);
    for name in &names[..names.len() - 1] {
        let child = rustix::fs::openat(
            &directory,
            name,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .map_err(unix_error)?;
        directory = File::from(child);
    }
    let descriptor = rustix::fs::openat(
        &directory,
        &names[names.len() - 1],
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::NONBLOCK
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(unix_error)?;
    let file = File::from(descriptor);
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(SecurePathError::Unsafe);
    }
    if metadata.len() > max_bytes {
        return Err(SecurePathError::TooLarge);
    }
    let opened = OpenedRegular {
        file,
        identity: unix_regular_identity(&metadata),
        size: metadata.len(),
        mode: metadata.mode(),
        path: trusted_root.join(relative),
    };
    opened.verify()?;
    Ok(opened)
}

#[cfg(unix)]
fn verify_opened(opened: &OpenedRegular) -> Result<(), SecurePathError> {
    use std::os::unix::fs::MetadataExt as _;

    let handle = opened.file.metadata()?;
    let path = fs::symlink_metadata(&opened.path)?;
    if !handle.is_file()
        || !path.is_file()
        || path.file_type().is_symlink()
        || handle.nlink() != 1
        || path.nlink() != 1
    {
        return Err(SecurePathError::Unsafe);
    }
    let handle_identity = unix_regular_identity(&handle);
    let path_identity = unix_regular_identity(&path);
    if handle_identity != opened.identity
        || path_identity != opened.identity
        || handle.len() != opened.size
        || path.len() != opened.size
    {
        return Err(SecurePathError::Changed);
    }
    Ok(())
}

#[cfg(windows)]
fn open_regular(path: &Path, max_bytes: u64) -> Result<OpenedRegular, SecurePathError> {
    use fence_windows::{NodeKind, RootHandle};
    use std::os::windows::fs::MetadataExt as _;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    let path_metadata = fs::symlink_metadata(path)?;
    if !path_metadata.is_file()
        || path_metadata.file_type().is_symlink()
        || path_metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(SecurePathError::Unsafe);
    }
    let parent = path.parent().ok_or(SecurePathError::Unsafe)?;
    let name = path.file_name().ok_or(SecurePathError::Unsafe)?;
    let root = RootHandle::open(parent).map_err(windows_error)?;
    let node = root
        .directory()
        .open_named_child(name)
        .map_err(windows_error)?;
    let metadata = node.metadata();
    if metadata.kind != NodeKind::RegularFile || metadata.link_count != 1 {
        return Err(SecurePathError::Unsafe);
    }
    if metadata.size > max_bytes {
        return Err(SecurePathError::TooLarge);
    }
    node.verify_path_identity().map_err(windows_error)?;
    let file = node.try_clone_file().map_err(windows_error)?;
    let opened = OpenedRegular {
        file,
        identity: StablePathIdentity {
            volume_serial: metadata.identity.volume_serial,
            file_id: metadata.identity.file_id,
        },
        size: metadata.size,
        node,
    };
    opened.verify()?;
    Ok(opened)
}

#[cfg(windows)]
fn open_relative_regular(
    trusted_root: &Path,
    relative: &Path,
    max_bytes: u64,
) -> Result<OpenedRegular, SecurePathError> {
    use fence_windows::{NodeKind, RootHandle};

    let names = checked_relative_names(relative)?;
    let mut directory = RootHandle::open(trusted_root)
        .map_err(windows_error)?
        .into_directory();
    for name in &names[..names.len() - 1] {
        directory = open_windows_child(&directory, name)?
            .into_directory()
            .map_err(windows_error)?;
    }
    let node = open_windows_child(&directory, &names[names.len() - 1])?;
    let metadata = node.metadata();
    if metadata.kind != NodeKind::RegularFile || metadata.link_count != 1 {
        return Err(SecurePathError::Unsafe);
    }
    if metadata.size > max_bytes {
        return Err(SecurePathError::TooLarge);
    }
    node.verify_path_identity().map_err(windows_error)?;
    let file = node.try_clone_file().map_err(windows_error)?;
    let opened = OpenedRegular {
        file,
        identity: StablePathIdentity {
            volume_serial: metadata.identity.volume_serial,
            file_id: metadata.identity.file_id,
        },
        size: metadata.size,
        node,
    };
    opened.verify()?;
    Ok(opened)
}

// The pinned dependency reports both absence and an identity race as
// IdentityChanged in open_named_child. Resolve absence from the pinned directory
// inventory, then let open_child retain its no-follow identity verification.
#[cfg(windows)]
fn open_windows_child(
    directory: &fence_windows::DirectoryHandle,
    name: &std::ffi::OsStr,
) -> Result<fence_windows::NodeHandle, SecurePathError> {
    let entry = directory
        .entries()
        .map_err(windows_error)?
        .into_iter()
        .find(|entry| entry.name == name)
        .ok_or_else(|| {
            SecurePathError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                "child does not exist",
            ))
        })?;
    directory.open_child(&entry).map_err(windows_error)
}

#[cfg(windows)]
fn verify_opened(opened: &OpenedRegular) -> Result<(), SecurePathError> {
    use fence_windows::NodeKind;

    let metadata = opened.node.refresh_metadata().map_err(windows_error)?;
    let identity = StablePathIdentity {
        volume_serial: metadata.identity.volume_serial,
        file_id: metadata.identity.file_id,
    };
    if metadata.kind != NodeKind::RegularFile || metadata.link_count != 1 {
        return Err(SecurePathError::Unsafe);
    }
    if identity != opened.identity || metadata.size != opened.size {
        return Err(SecurePathError::Changed);
    }
    opened
        .node
        .verify_path_identity()
        .map_err(|_| SecurePathError::Changed)
}

#[cfg(unix)]
fn inspect_directory_identity_impl(path: &Path) -> Result<StablePathIdentity, SecurePathError> {
    use std::os::unix::fs::MetadataExt as _;

    let before = fs::symlink_metadata(path)?;
    if !before.is_dir() || before.file_type().is_symlink() {
        return Err(SecurePathError::Unsafe);
    }
    let file = File::open(path)?;
    let opened = file.metadata()?;
    let after = fs::symlink_metadata(path)?;
    if !opened.is_dir()
        || !after.is_dir()
        || after.file_type().is_symlink()
        || opened.dev() != before.dev()
        || opened.ino() != before.ino()
        || after.dev() != before.dev()
        || after.ino() != before.ino()
    {
        return Err(SecurePathError::Changed);
    }
    Ok(StablePathIdentity {
        device: opened.dev(),
        inode: opened.ino(),
        generation_seconds: 0,
        generation_nanoseconds: 0,
    })
}

#[cfg(windows)]
fn inspect_directory_identity_impl(path: &Path) -> Result<StablePathIdentity, SecurePathError> {
    use fence_windows::{NodeKind, RootHandle};
    use std::os::windows::fs::MetadataExt as _;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    let before = fs::symlink_metadata(path)?;
    if !before.is_dir()
        || before.file_type().is_symlink()
        || before.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(SecurePathError::Unsafe);
    }
    let first = RootHandle::open(path).map_err(windows_error)?;
    let metadata = first.directory().metadata();
    if metadata.kind != NodeKind::Directory {
        return Err(SecurePathError::Unsafe);
    }
    let identity = StablePathIdentity {
        volume_serial: metadata.identity.volume_serial,
        file_id: metadata.identity.file_id,
    };
    let after = fs::symlink_metadata(path)?;
    if !after.is_dir()
        || after.file_type().is_symlink()
        || after.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(SecurePathError::Unsafe);
    }
    let second = RootHandle::open(path).map_err(windows_error)?;
    let current = second.directory().metadata();
    let current_identity = StablePathIdentity {
        volume_serial: current.identity.volume_serial,
        file_id: current.identity.file_id,
    };
    if current.kind != NodeKind::Directory || current_identity != identity {
        return Err(SecurePathError::Changed);
    }
    Ok(identity)
}

#[cfg(not(any(unix, windows)))]
fn open_regular(_: &Path, _: u64) -> Result<OpenedRegular, SecurePathError> {
    Err(SecurePathError::Unsupported)
}

#[cfg(not(any(unix, windows)))]
fn open_relative_regular(_: &Path, _: &Path, _: u64) -> Result<OpenedRegular, SecurePathError> {
    Err(SecurePathError::Unsupported)
}

#[cfg(not(any(unix, windows)))]
fn verify_opened(_: &OpenedRegular) -> Result<(), SecurePathError> {
    Err(SecurePathError::Unsupported)
}

#[cfg(not(any(unix, windows)))]
fn inspect_directory_identity_impl(_: &Path) -> Result<StablePathIdentity, SecurePathError> {
    Err(SecurePathError::Unsupported)
}

#[cfg(windows)]
fn windows_error(error: fence_windows::WindowsError) -> SecurePathError {
    match error {
        fence_windows::WindowsError::Io { source, .. } => SecurePathError::Io(source),
        fence_windows::WindowsError::IdentityChanged => SecurePathError::Changed,
        other => SecurePathError::Io(io::Error::other(other.to_string())),
    }
}

#[cfg(unix)]
fn unix_error(error: rustix::io::Errno) -> SecurePathError {
    SecurePathError::Io(io::Error::from_raw_os_error(error.raw_os_error()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn missing_relative_files_remain_distinct_from_invalid_or_changed_paths() {
        let root = tempfile::tempdir().unwrap();
        for name in ["__variant", "absent/manifest.xml"] {
            assert!(matches!(
                read_relative_regular_file(root.path(), Path::new(name), 64),
                Err(SecurePathError::Io(error)) if error.kind() == io::ErrorKind::NotFound
            ));
        }
        fs::write(root.path().join("__variant"), b"modding.xml").unwrap();
        assert_eq!(
            read_relative_regular_file(root.path(), Path::new("__variant"), 64).unwrap(),
            b"modding.xml"
        );
        assert!(!matches!(
            read_relative_regular_file(root.path(), Path::new("../escape"), 64),
            Err(SecurePathError::Io(error)) if error.kind() == io::ErrorKind::NotFound
        ));
    }

    #[cfg(windows)]
    #[test]
    fn windows_identity_races_are_not_missing_optional_files() {
        assert!(matches!(
            windows_error(fence_windows::WindowsError::IdentityChanged),
            SecurePathError::Changed
        ));
        assert!(matches!(
            windows_error(fence_windows::WindowsError::Io {
                operation: "test permission denial",
                source: io::Error::from(io::ErrorKind::PermissionDenied),
            }),
            SecurePathError::Io(error) if error.kind() == io::ErrorKind::PermissionDenied
        ));
    }

    #[test]
    fn relative_hash_is_bounded_and_rejects_aliases() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("input"), b"payload").unwrap();
        let actual = inspect_relative_regular_file(root.path(), Path::new("input"), 7).unwrap();
        assert_eq!(
            actual,
            inspect_regular_file(&root.path().join("input"), 7).unwrap()
        );
        assert!(matches!(
            inspect_relative_regular_file(root.path(), Path::new("input"), 6),
            Err(SecurePathError::TooLarge)
        ));
        std::fs::hard_link(root.path().join("input"), root.path().join("alias")).unwrap();
        assert!(matches!(
            inspect_relative_regular_file(root.path(), Path::new("input"), 7),
            Err(SecurePathError::Unsafe)
        ));
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            std::fs::write(outside.path().join("input"), b"payload").unwrap();
            std::os::unix::fs::symlink(outside.path(), root.path().join("outside")).unwrap();
            assert!(
                inspect_relative_regular_file(root.path(), Path::new("outside/input"), 7).is_err()
            );
        }
    }

    use super::*;

    #[test]
    fn verified_copy_preserves_content_and_identity_is_stable() {
        let root = tempfile::tempdir().unwrap();
        let source_root = root.path().join("source-root");
        fs::create_dir(&source_root).unwrap();
        let source = source_root.join("source");
        let destination = root.path().join("destination");
        fs::write(&source, b"content").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&source, fs::Permissions::from_mode(0o4750)).unwrap();
        }
        let copied = copy_relative_regular_file_verified(
            &source_root,
            Path::new("source"),
            &destination,
            64,
        )
        .unwrap();
        assert_eq!(copied.sha256(), hex::encode(Sha256::digest(b"content")));
        assert_eq!(copied, inspect_regular_file(&destination, 64).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(&destination).unwrap().permissions().mode() & 0o7777,
                0o750
            );
        }
    }

    #[test]
    fn verified_copy_can_write_through_a_caller_owned_handle() {
        let root = tempfile::tempdir().unwrap();
        let source_root = root.path().join("source-root");
        fs::create_dir(&source_root).unwrap();
        fs::write(source_root.join("source"), b"content").unwrap();
        let destination = root.path().join("destination");
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&destination)
            .unwrap();
        let (size, sha256) = copy_relative_regular_file_to_open_file_verified(
            &source_root,
            Path::new("source"),
            &mut output,
            64,
        )
        .unwrap();
        assert_eq!(size, 7);
        assert_eq!(sha256, hex::encode(Sha256::digest(b"content")));
        assert_eq!(fs::read(destination).unwrap(), b"content");
    }

    #[test]
    fn relative_copy_rejects_parent_link_escape() {
        let root = tempfile::tempdir().unwrap();
        let trusted = root.path().join("trusted");
        let outside = root.path().join("outside");
        fs::create_dir(&trusted).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("secret"), b"secret").unwrap();
        let link = trusted.join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        #[cfg(windows)]
        if let Err(error) = std::os::windows::fs::symlink_dir(&outside, &link) {
            if error.raw_os_error() == Some(1314)
                || matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
                )
            {
                return;
            }
            panic!("directory-link setup failed unexpectedly: {error}");
        }

        let destination = root.path().join("destination");
        assert!(copy_relative_regular_file_verified(
            &trusted,
            Path::new("link/secret"),
            &destination,
            64,
        )
        .is_err());
        assert!(!destination.exists());
    }

    #[test]
    fn regular_file_inspection_rejects_hardlinks() {
        let root = tempfile::tempdir().unwrap();
        let original = root.path().join("original");
        let alias = root.path().join("alias");
        fs::write(&original, b"content").unwrap();
        match fs::hard_link(&original, &alias) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
                ) =>
            {
                return;
            }
            Err(error) => panic!("hard-link setup failed unexpectedly: {error}"),
        }
        assert!(matches!(
            inspect_regular_file(&original, 64),
            Err(SecurePathError::Unsafe)
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_content_mutation_preserves_object_identity() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file");
        fs::write(&path, b"before").unwrap();
        let before = inspect_regular_file(&path, 64).unwrap();
        fs::write(&path, b"after").unwrap();
        let after = inspect_regular_file(&path, 64).unwrap();
        assert_eq!(before.identity(), after.identity());
        assert_ne!(before.sha256(), after.sha256());
    }

    #[cfg(unix)]
    #[test]
    fn unix_replacement_changes_verified_identity() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file");
        let replacement = root.path().join("replacement");
        fs::write(&path, b"same").unwrap();
        fs::write(&replacement, b"same").unwrap();
        let before = inspect_regular_file(&path, 64).unwrap();
        fs::remove_file(&path).unwrap();
        fs::rename(&replacement, &path).unwrap();
        let after = inspect_regular_file(&path, 64).unwrap();
        assert_ne!(before.identity(), after.identity());
    }

    #[cfg(windows)]
    #[test]
    fn windows_replacement_changes_verified_identity() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file");
        fs::write(&path, b"same").unwrap();
        let before = inspect_regular_file(&path, 64).unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"same").unwrap();
        let after = inspect_regular_file(&path, 64).unwrap();
        assert_ne!(before.identity(), after.identity());
    }
}
