#![forbid(unsafe_code)]
#![warn(clippy::all)]

use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;
use tempfile::{Builder, TempDir};
use thiserror::Error;

mod entries;
mod manifest;
mod raw_package;

use entries::{extract, inventory, validate_tree};
use manifest::{normalize_legacy_manifest, read_manifest};

pub use raw_package::{RawPackage, RawPatch, RawPlan, MAX_CHAPTER, ROOT_DATA};

const COPY_BUFFER_BYTES: usize = 64 * 1024;

fn clone_file_at_start(file: &File) -> io::Result<File> {
    let mut cloned = file.try_clone()?;
    cloned.seek(SeekFrom::Start(0))?;
    Ok(cloned)
}

struct ArchiveSource {
    file: File,
    len: u64,
    modified: SystemTime,
}

fn open_archive_source(archive: &Path) -> Result<ArchiveSource, ImportError> {
    let parent = archive
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = archive.file_name().ok_or(ImportError::InvalidSource)?;
    let parent = fs::canonicalize(parent).map_err(|_| ImportError::InvalidSource)?;
    let file =
        deltamod_tools_runtime::open_relative_regular_file(&parent, Path::new(name), u64::MAX)
            .map_err(|_| ImportError::InvalidSource)?;
    let metadata = file.metadata()?;
    Ok(ArchiveSource {
        file,
        len: metadata.len(),
        modified: metadata.modified()?,
    })
}

fn verify_archive_source_stable(source: &ArchiveSource) -> Result<(), ImportError> {
    let metadata = source.file.metadata()?;
    if metadata.len() != source.len || metadata.modified()? != source.modified {
        return Err(ImportError::InvalidSource);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArchiveFormat {
    Zip,
    TarGz,
    TarLzma,
    SevenZip,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    pub max_entries: usize,
    pub max_archive_bytes: u64,
    pub max_entry_bytes: u64,
    pub max_expanded_bytes: u64,
    pub max_ratio: u64,
    pub max_depth: usize,
    pub max_manifest_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_entries: 20_000,
            max_archive_bytes: 2 * 1024 * 1024 * 1024,
            max_entry_bytes: 2 * 1024 * 1024 * 1024,
            max_expanded_bytes: 4 * 1024 * 1024 * 1024,
            max_ratio: 200,
            max_depth: 32,
            max_manifest_bytes: 1024 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DuplicateDecision {
    Replace,
    KeepExisting,
    Cancel,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExistingMod<'a> {
    pub package_id: &'a str,
    pub destination: &'a Path,
    pub old_version: Option<&'a str>,
    pub new_version: Option<&'a str>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportResult {
    pub destination: PathBuf,
    pub package_id: String,
    pub format: ArchiveFormat,
    pub files: usize,
    pub expanded_bytes: u64,
    pub replaced_existing: bool,
}

pub struct StagedModArchive {
    _staging: TempDir,
    content_root: PathBuf,
    package_id: String,
    version: Option<String>,
    pub format: ArchiveFormat,
    pub files: usize,
    pub expanded_bytes: u64,
}

impl StagedModArchive {
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.content_root
    }

    #[must_use]
    pub fn package_id(&self) -> &str {
        &self.package_id
    }

    #[must_use]
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    pub fn bind_identity(&self, unique_id: &str) -> Result<(), ImportError> {
        if unique_id.is_empty() || unique_id.len() > 256 || unique_id.chars().any(char::is_control)
        {
            return Err(ImportError::Manifest("installed identity is invalid"));
        }
        let identity = serde_json::to_vec(&serde_json::json!({
            "uniqueId": unique_id,
            "new": false
        }))
        .map_err(|_| ImportError::Manifest("identity metadata is invalid"))?;
        fs::write(self.content_root.join("__deltaID.json"), identity)?;
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GameImportResult {
    pub root: PathBuf,
    pub format: ArchiveFormat,
    pub files: usize,
    pub expanded_bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LegacySourceMetadata {
    pub gamebanana_id: String,
    pub gamebanana_model: String,
}

impl LegacySourceMetadata {
    pub fn new(id: impl Into<String>, model: impl Into<String>) -> Result<Self, ImportError> {
        let value = Self {
            gamebanana_id: id.into(),
            gamebanana_model: model.into(),
        };
        if value.gamebanana_id.is_empty()
            || value.gamebanana_id.len() > 100
            || value.gamebanana_id.chars().any(char::is_control)
            || value.gamebanana_model.is_empty()
            || value.gamebanana_model.len() > 32
            || !value
                .gamebanana_model
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric())
        {
            return Err(ImportError::Manifest(
                "GameBanana source metadata is invalid",
            ));
        }
        Ok(value)
    }
}

#[derive(Debug, Error)]
pub enum ImportError {
    #[error("ARCHIVE_CANCELLED: archive import was cancelled")]
    Cancelled,
    #[error("ARCHIVE_UNSUPPORTED: unsupported or malformed archive")]
    Unsupported,
    #[error("ARCHIVE_UNSUPPORTED: RAR archives are not supported; re-pack the mod as .zip or .7z")]
    Rar,
    #[error("ARCHIVE_SOURCE: archive source is not a private regular file")]
    InvalidSource,
    #[error("ARCHIVE_LIMIT: {0}")]
    Limit(&'static str),
    #[error("ARCHIVE_UNSAFE_PATH: {0}")]
    UnsafePath(String),
    #[error("ARCHIVE_DUPLICATE_PATH: {0}")]
    DuplicatePath(String),
    #[error("ARCHIVE_ENTRY_TYPE: links and special entries are forbidden: {0}")]
    EntryType(String),
    #[error("ARCHIVE_MANIFEST: {0}")]
    Manifest(&'static str),
    #[error("ARCHIVE_DESTINATION: {0}")]
    Destination(&'static str),
    #[error("ARCHIVE_KEPT_EXISTING: existing mod was kept")]
    KeptExisting,
    #[error("ARCHIVE_IO: {0}")]
    Io(#[from] io::Error),
    #[error("ARCHIVE_FORMAT: {0}")]
    Format(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EntryKind {
    File,
    Directory,
}

#[derive(Clone, Debug)]
struct EntryPlan {
    path: PathBuf,
    folded: String,
    size: u64,
    compressed: Option<u64>,
    kind: EntryKind,
}

#[derive(Debug)]
struct Inventory {
    entries: Vec<EntryPlan>,
    files: usize,
    expanded: u64,
}

#[derive(Debug)]
struct Manifest {
    package_id: String,
    version: Option<String>,
}

struct LimitedWriter<'a, C> {
    file: File,
    written: u64,
    limit: u64,
    cancelled: &'a C,
}

impl<C: Fn() -> bool> Write for LimitedWriter<'_, C> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if (self.cancelled)() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let next = self
            .written
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| io::Error::other("LZMA output size overflow"))?;
        if next > self.limit {
            return Err(io::Error::other("LZMA output size limit exceeded"));
        }
        let written = self.file.write(bytes)?;
        self.written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn decode_lzma<C: Fn() -> bool>(
    archive: &ArchiveSource,
    limit: u64,
    cancelled: &C,
) -> Result<tempfile::NamedTempFile, ImportError> {
    let decoded = tempfile::NamedTempFile::new()?;
    let mut writer = LimitedWriter {
        file: clone_file_at_start(decoded.as_file())?,
        written: 0,
        limit,
        cancelled,
    };
    lzma_rs::lzma_decompress(
        &mut BufReader::new(clone_file_at_start(&archive.file)?),
        &mut writer,
    )
    .map_err(|error| {
        if cancelled() {
            ImportError::Cancelled
        } else {
            ImportError::Format(error.to_string())
        }
    })?;
    writer.flush()?;
    Ok(decoded)
}

fn decode_lzma_once<C: Fn() -> bool>(
    archive: &ArchiveSource,
    format: ArchiveFormat,
    limits: Limits,
    cancelled: &C,
) -> Result<Option<tempfile::NamedTempFile>, ImportError> {
    if format != ArchiveFormat::TarLzma {
        return Ok(None);
    }
    decode_lzma(archive, limits.max_expanded_bytes, cancelled).map(Some)
}

pub fn detect_format(path: &Path) -> Result<ArchiveFormat, ImportError> {
    let source = open_archive_source(path)?;
    detect_format_file(&source)
}

fn detect_format_file(source: &ArchiveSource) -> Result<ArchiveFormat, ImportError> {
    let mut file = clone_file_at_start(&source.file)?;
    let mut signature = [0_u8; 8];
    let read = file.read(&mut signature)?;
    let bytes = &signature[..read];
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        return Ok(ArchiveFormat::Zip);
    }
    if bytes.starts_with(b"7z\xBC\xAF\x27\x1C") {
        return Ok(ArchiveFormat::SevenZip);
    }
    if bytes.starts_with(&[0x1f, 0x8b]) {
        return Ok(ArchiveFormat::TarGz);
    }
    // RAR starts with "Rar!" (0x52), which would otherwise pass the LZMA property check.
    if bytes.starts_with(b"Rar!\x1a\x07") {
        return Err(ImportError::Rar);
    }
    // LZMA-alone property bytes are 0..=224. The following dictionary size is
    // validated by the decoder; tar validation prevents treating arbitrary data as an archive.
    if bytes.first().is_some_and(|value| *value <= 224) {
        return Ok(ArchiveFormat::TarLzma);
    }
    Err(ImportError::Unsupported)
}

pub fn import_archive<C, D>(
    archive: &Path,
    packet_root: &Path,
    limits: Limits,
    cancelled: C,
    duplicate: D,
) -> Result<ImportResult, ImportError>
where
    C: Fn() -> bool,
    D: FnOnce(ExistingMod<'_>) -> DuplicateDecision,
{
    import_archive_with_source(archive, packet_root, limits, None, cancelled, duplicate)
}

/// Extracts and validates a mod archive without publishing it. The returned
/// private staging directory is deleted automatically unless the caller keeps
/// the object alive while a transactional publisher consumes its files.
pub fn stage_mod_archive<C: Fn() -> bool>(
    archive: &Path,
    staging_parent: &Path,
    limits: Limits,
    cancelled: C,
) -> Result<StagedModArchive, ImportError> {
    check_cancelled(&cancelled)?;
    validate_limits(limits)?;
    let source = open_archive_source(archive)?;
    if source.len == 0 || source.len > limits.max_archive_bytes {
        return Err(ImportError::InvalidSource);
    }
    fs::create_dir_all(staging_parent)?;
    let parent_metadata = fs::symlink_metadata(staging_parent)?;
    if !parent_metadata.is_dir() || parent_metadata.file_type().is_symlink() {
        return Err(ImportError::Destination("archive staging parent is unsafe"));
    }
    let staging_parent = fs::canonicalize(staging_parent)?;
    let format = detect_format_file(&source)?;
    let decoded_lzma = decode_lzma_once(&source, format, limits, &cancelled)?;
    let inventory = inventory(
        &source,
        format,
        decoded_lzma.as_ref(),
        source.len,
        limits,
        &cancelled,
    )?;
    verify_archive_source_stable(&source)?;
    let staging = Builder::new()
        .prefix(".mod-lifecycle-")
        .tempdir_in(staging_parent)?;
    extract(
        &source,
        format,
        decoded_lzma.as_ref(),
        &inventory,
        staging.path(),
        limits,
        &cancelled,
    )?;
    verify_archive_source_stable(&source)?;
    validate_tree(staging.path(), limits, &cancelled)?;
    let content_root = identify_content_root(staging.path())?;
    normalize_legacy_manifest(&content_root, limits.max_manifest_bytes)?;
    // Conversion can replace a JSON file with a larger TOML file and can
    // introduce canonical names (for example, meta.toml). Re-run the same
    // containment, collision and expanded-size checks over the normalized
    // tree before exposing it to a lifecycle caller.
    validate_tree(staging.path(), limits, &cancelled)?;
    let manifest = read_manifest(&content_root, limits.max_manifest_bytes)?;
    if !content_root.join("modding.xml").is_file() {
        return Err(ImportError::Manifest("root modding.xml is missing"));
    }
    check_cancelled(&cancelled)?;
    Ok(StagedModArchive {
        _staging: staging,
        content_root,
        package_id: manifest.package_id,
        version: manifest.version,
        format,
        files: inventory.files,
        expanded_bytes: inventory.expanded,
    })
}

/// Extracts a downloaded game into a missing private destination and publishes it
/// only after the complete tree and the packaged executable contract validate.
pub fn import_game_archive<C: Fn() -> bool>(
    archive: &Path,
    destination: &Path,
    executable: &str,
    limits: Limits,
    cancelled: C,
) -> Result<GameImportResult, ImportError> {
    check_cancelled(&cancelled)?;
    validate_limits(limits)?;
    if executable.is_empty()
        || executable.len() > 160
        || executable.contains(['/', '\\'])
        || executable.chars().any(char::is_control)
        || destination.exists()
    {
        return Err(ImportError::Destination("invalid game destination"));
    }
    let source = open_archive_source(archive)?;
    if source.len == 0 || source.len > limits.max_archive_bytes {
        return Err(ImportError::InvalidSource);
    }
    let parent = destination
        .parent()
        .ok_or(ImportError::Destination("game destination has no parent"))?;
    fs::create_dir_all(parent)?;
    let parent_metadata = fs::symlink_metadata(parent)?;
    if !parent_metadata.is_dir() || parent_metadata.file_type().is_symlink() {
        return Err(ImportError::Destination(
            "game destination parent is unsafe",
        ));
    }
    let parent = fs::canonicalize(parent)?;
    let format = detect_format_file(&source)?;
    let decoded_lzma = decode_lzma_once(&source, format, limits, &cancelled)?;
    let inventory = inventory(
        &source,
        format,
        decoded_lzma.as_ref(),
        source.len,
        limits,
        &cancelled,
    )?;
    verify_archive_source_stable(&source)?;
    let staging = Builder::new().prefix(".game-import-").tempdir_in(&parent)?;
    extract(
        &source,
        format,
        decoded_lzma.as_ref(),
        &inventory,
        staging.path(),
        limits,
        &cancelled,
    )?;
    verify_archive_source_stable(&source)?;
    validate_tree(staging.path(), limits, &cancelled)?;
    let content_root = identify_content_root(staging.path())?;
    let executable_path = content_root.join(executable);
    let executable_metadata = fs::symlink_metadata(&executable_path)
        .map_err(|_| ImportError::Destination("packaged game executable is missing"))?;
    if !executable_metadata.is_file() || executable_metadata.file_type().is_symlink() {
        return Err(ImportError::Destination(
            "packaged game executable is invalid",
        ));
    }
    check_cancelled(&cancelled)?;
    let commit_source = if content_root == staging.path() {
        staging.keep()
    } else {
        let detached = Builder::new().prefix(".game-commit-").tempdir_in(&parent)?;
        fs::remove_dir(detached.path())?;
        fs::rename(&content_root, detached.path())?;
        detached.keep()
    };
    fs::rename(&commit_source, destination)?;
    Ok(GameImportResult {
        root: destination.to_path_buf(),
        format,
        files: inventory.files,
        expanded_bytes: inventory.expanded,
    })
}

/// Extracts a downloaded archive into a missing private destination and
/// publishes it only after the complete tree validates. Unlike
/// [`import_game_archive`] no packaged executable is required; used for
/// archives that carry only data files (Windows reference folders).
pub fn extract_archive_bounded<C, P>(
    archive: &Path,
    destination: &Path,
    limits: Limits,
    preserve_top_level_dir: P,
    cancelled: C,
) -> Result<GameImportResult, ImportError>
where
    C: Fn() -> bool,
    // A single top-level directory whose name is itself meaningful content
    // (e.g. `chapter3_windows`) is kept rather than unwrapped.
    P: Fn(&str) -> bool,
{
    check_cancelled(&cancelled)?;
    validate_limits(limits)?;
    if destination.exists() {
        return Err(ImportError::Destination("destination already exists"));
    }
    let source = open_archive_source(archive)?;
    if source.len == 0 || source.len > limits.max_archive_bytes {
        return Err(ImportError::InvalidSource);
    }
    let parent = destination
        .parent()
        .ok_or(ImportError::Destination("destination has no parent"))?;
    fs::create_dir_all(parent)?;
    let parent_metadata = fs::symlink_metadata(parent)?;
    if !parent_metadata.is_dir() || parent_metadata.file_type().is_symlink() {
        return Err(ImportError::Destination("destination parent is unsafe"));
    }
    let parent = fs::canonicalize(parent)?;
    let format = detect_format_file(&source)?;
    let decoded_lzma = decode_lzma_once(&source, format, limits, &cancelled)?;
    let inventory = inventory(
        &source,
        format,
        decoded_lzma.as_ref(),
        source.len,
        limits,
        &cancelled,
    )?;
    verify_archive_source_stable(&source)?;
    let staging = Builder::new()
        .prefix(".archive-extract-")
        .tempdir_in(&parent)?;
    extract(
        &source,
        format,
        decoded_lzma.as_ref(),
        &inventory,
        staging.path(),
        limits,
        &cancelled,
    )?;
    verify_archive_source_stable(&source)?;
    validate_tree(staging.path(), limits, &cancelled)?;
    let content_root = identify_content_root_preserving(staging.path(), &preserve_top_level_dir)?;
    check_cancelled(&cancelled)?;
    let commit_source = if content_root == staging.path() {
        staging.keep()
    } else {
        let detached = Builder::new()
            .prefix(".archive-commit-")
            .tempdir_in(&parent)?;
        fs::remove_dir(detached.path())?;
        fs::rename(&content_root, detached.path())?;
        detached.keep()
    };
    fs::rename(&commit_source, destination)?;
    Ok(GameImportResult {
        root: destination.to_path_buf(),
        format,
        files: inventory.files,
        expanded_bytes: inventory.expanded,
    })
}

pub fn import_archive_with_source<C, D>(
    archive: &Path,
    packet_root: &Path,
    limits: Limits,
    source_metadata: Option<&LegacySourceMetadata>,
    cancelled: C,
    duplicate: D,
) -> Result<ImportResult, ImportError>
where
    C: Fn() -> bool,
    D: FnOnce(ExistingMod<'_>) -> DuplicateDecision,
{
    import_archive_with_resolver(
        archive,
        packet_root,
        limits,
        source_metadata,
        cancelled,
        duplicate,
        |_| None,
    )
}

/// Like [`import_archive_with_source`], but a package with no manifest that
/// contains patch files (a Deltahub/G3M "raw" package) is passed to `resolve`.
/// Returning `None` cancels the import.
pub fn import_archive_with_resolver<C, D, R>(
    archive: &Path,
    packet_root: &Path,
    limits: Limits,
    source_metadata: Option<&LegacySourceMetadata>,
    cancelled: C,
    duplicate: D,
    resolve: R,
) -> Result<ImportResult, ImportError>
where
    C: Fn() -> bool,
    D: FnOnce(ExistingMod<'_>) -> DuplicateDecision,
    R: FnOnce(&RawPackage) -> Option<RawPlan>,
{
    check_cancelled(&cancelled)?;
    validate_limits(limits)?;
    let source = open_archive_source(archive)?;
    if source.len == 0 || source.len > limits.max_archive_bytes {
        return Err(ImportError::Limit("compressed archive size limit exceeded"));
    }

    let format = detect_format_file(&source)?;
    let decoded_lzma = decode_lzma_once(&source, format, limits, &cancelled)?;
    let inventory = inventory(
        &source,
        format,
        decoded_lzma.as_ref(),
        source.len,
        limits,
        &cancelled,
    )?;
    verify_archive_source_stable(&source)?;

    fs::create_dir_all(packet_root)?;
    let packet_root = fs::canonicalize(packet_root)?;
    let staging = Builder::new()
        .prefix(".mod-import-")
        .tempdir_in(&packet_root)?;
    extract(
        &source,
        format,
        decoded_lzma.as_ref(),
        &inventory,
        staging.path(),
        limits,
        &cancelled,
    )?;
    verify_archive_source_stable(&source)?;
    validate_tree(staging.path(), limits, &cancelled)?;
    let content_root = identify_content_root(staging.path())?;
    normalize_legacy_manifest(&content_root, limits.max_manifest_bytes)?;
    if fs::symlink_metadata(content_root.join("meta.toml")).is_err() {
        if let Some(package) = raw_package::inspect(&content_root)? {
            let plan = resolve(&package).ok_or(ImportError::Cancelled)?;
            check_cancelled(&cancelled)?;
            raw_package::write_manifest(&content_root, &package, &plan, limits.max_manifest_bytes)?;
        }
    }
    validate_tree(staging.path(), limits, &cancelled)?;
    let manifest = read_manifest(&content_root, limits.max_manifest_bytes)?;
    if !content_root.join("modding.xml").is_file() {
        return Err(ImportError::Manifest("root modding.xml is missing"));
    }
    if let Some(source_metadata) = source_metadata {
        write_source_metadata(&content_root, limits.max_manifest_bytes, source_metadata)?;
    }

    let destination = packet_root.join(&manifest.package_id);
    if destination.parent() != Some(packet_root.as_path()) {
        return Err(ImportError::Destination(
            "package destination escaped packet root",
        ));
    }
    let existing_version = if destination.exists() {
        read_manifest(&destination, limits.max_manifest_bytes)
            .ok()
            .and_then(|value| value.version)
    } else {
        None
    };
    let decision = if destination.exists() {
        duplicate(ExistingMod {
            package_id: &manifest.package_id,
            destination: &destination,
            old_version: existing_version.as_deref(),
            new_version: manifest.version.as_deref(),
        })
    } else {
        DuplicateDecision::Replace
    };
    match decision {
        DuplicateDecision::KeepExisting => {
            return Err(ImportError::KeptExisting);
        }
        DuplicateDecision::Cancel => return Err(ImportError::Cancelled),
        DuplicateDecision::Replace => {}
    }
    check_cancelled(&cancelled)?;

    write_identity(&content_root, &destination)?;

    let commit_source = if content_root == staging.path() {
        staging.keep()
    } else {
        let detached = Builder::new()
            .prefix(".mod-commit-")
            .tempdir_in(&packet_root)?;
        fs::remove_dir(detached.path())?;
        fs::rename(&content_root, detached.path())?;
        detached.keep()
    };
    let replaced_existing = destination.exists();
    commit(commit_source, &destination, replaced_existing)?;
    Ok(ImportResult {
        destination,
        package_id: manifest.package_id,
        format,
        files: inventory.files,
        expanded_bytes: inventory.expanded,
        replaced_existing,
    })
}

fn write_identity(root: &Path, destination: &Path) -> Result<(), ImportError> {
    let existing = destination.join("__deltaID.json");
    let existing_bytes = match fs::symlink_metadata(&existing) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => Some(
            deltamod_tools_runtime::read_relative_regular_file(
                destination,
                Path::new("__deltaID.json"),
                64 * 1024,
            )
            .map_err(|_| ImportError::Manifest("installed identity is unsafe"))?,
        ),
        Ok(_) => return Err(ImportError::Manifest("installed identity is unsafe")),
    };
    let identity = existing_bytes
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .filter(|value| {
            value
                .get("uniqueId")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|id| {
                    !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)
                })
        })
        .unwrap_or_else(|| {
            serde_json::json!({
                "uniqueId": uuid::Uuid::new_v4().to_string(),
                "new": true
            })
        });
    let bytes = serde_json::to_vec_pretty(&identity)
        .map_err(|_| ImportError::Manifest("mod identity could not be serialized"))?;
    fs::write(root.join("__deltaID.json"), bytes)?;
    Ok(())
}

fn write_source_metadata(
    root: &Path,
    max_bytes: u64,
    source: &LegacySourceMetadata,
) -> Result<(), ImportError> {
    let path = root.join("meta.toml");
    let bytes = crate::manifest::read_optional_manifest_file(
        root,
        "meta.toml",
        max_bytes,
        "meta.toml could not be read safely",
        "meta.toml has an invalid size",
    )?
    .ok_or(ImportError::Manifest("root meta.toml is missing"))?;
    let text =
        std::str::from_utf8(&bytes).map_err(|_| ImportError::Manifest("meta.toml is not UTF-8"))?;
    let mut value = toml::from_str::<toml::Value>(text)
        .map_err(|_| ImportError::Manifest("meta.toml is invalid"))?;
    let metadata = value
        .get_mut("metadata")
        .and_then(toml::Value::as_table_mut)
        .ok_or(ImportError::Manifest("metadata table is missing"))?;
    metadata.insert(
        "gamebanana_id".into(),
        toml::Value::String(source.gamebanana_id.clone()),
    );
    metadata.insert(
        "gamebanana_model".into(),
        toml::Value::String(source.gamebanana_model.clone()),
    );
    let serialized = toml::to_string(&value)
        .map_err(|_| ImportError::Manifest("meta.toml could not be serialized"))?;
    if serialized.len() as u64 > max_bytes {
        return Err(ImportError::Manifest("meta.toml has an invalid size"));
    }
    deltamod_storage_domain::atomic_write_bytes(&path, serialized.as_bytes(), false).map_err(
        |error| match error {
            deltamod_storage_domain::StorageError::Io(error) => ImportError::Io(error),
            _ => ImportError::Manifest("meta.toml could not be written safely"),
        },
    )?;
    Ok(())
}

fn validate_limits(limits: Limits) -> Result<(), ImportError> {
    if limits.max_entries == 0
        || limits.max_archive_bytes == 0
        || limits.max_entry_bytes == 0
        || limits.max_expanded_bytes == 0
        || limits.max_ratio == 0
        || limits.max_depth == 0
        || limits.max_manifest_bytes == 0
    {
        return Err(ImportError::Limit("limits must be non-zero"));
    }
    Ok(())
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> Result<(), ImportError> {
    if cancelled() {
        Err(ImportError::Cancelled)
    } else {
        Ok(())
    }
}

fn identify_content_root(staging: &Path) -> Result<PathBuf, ImportError> {
    identify_content_root_preserving(staging, |_| false)
}

fn identify_content_root_preserving<P: Fn(&str) -> bool>(
    staging: &Path,
    preserve: P,
) -> Result<PathBuf, ImportError> {
    let entries = fs::read_dir(staging)?.collect::<Result<Vec<_>, _>>()?;
    let content = entries
        .iter()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name != "__MACOSX" && name != ".DS_Store" && !name.starts_with("._")
        })
        .collect::<Vec<_>>();
    // Wrapper detection ignores Finder metadata only after the entire archive
    // was inventoried, size-bounded, extracted and link/path-validated. A lone
    // directory the caller still recognises as content is not a wrapper.
    if content.len() == 1 && content[0].file_type()?.is_dir() {
        let name = content[0].file_name();
        if preserve(&name.to_string_lossy()) {
            return Ok(staging.to_path_buf());
        }
        Ok(content[0].path())
    } else {
        Ok(staging.to_path_buf())
    }
}

static COMMIT_LOCK: Mutex<()> = Mutex::new(());

const COMMIT_JOURNAL_PREFIX: &str = ".mod-replace-";
const MAX_COMMIT_JOURNAL_BYTES: u64 = 4 * 1024;

fn valid_commit_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 160
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

fn valid_commit_destination_name(value: &str) -> bool {
    valid_commit_component(value)
        && value != "und.und.und"
        && !value.starts_with('.')
        && !value.ends_with('.')
        && value.len() <= 128
}

fn valid_commit_source_name(value: &str) -> bool {
    valid_commit_component(value)
        && (value.starts_with(".mod-import-") || value.starts_with(".mod-commit-"))
}

fn valid_commit_backup_name(value: &str) -> bool {
    valid_commit_component(value) && value.starts_with(".mod-backup-")
}

fn commit_journal_name(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    (name.starts_with(COMMIT_JOURNAL_PREFIX) && name.ends_with(".json")).then(|| name.to_owned())
}

fn read_commit_journal(
    path: &Path,
    root: &Path,
) -> Result<Option<(String, String, String)>, ImportError> {
    let Some(journal_name) = commit_journal_name(path) else {
        return Ok(None);
    };
    let bytes = deltamod_tools_runtime::read_relative_regular_file(
        root,
        Path::new(&journal_name),
        MAX_COMMIT_JOURNAL_BYTES,
    )
    .map_err(|_| ImportError::Destination("mod replacement journal is unsafe"))?;
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|_| ImportError::Destination("mod replacement journal is invalid"))?;
    if value
        .get("schemaVersion")
        .and_then(serde_json::Value::as_u64)
        != Some(1)
    {
        return Err(ImportError::Destination(
            "mod replacement journal is invalid",
        ));
    }
    let destination = value
        .get("destination")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let backup = value
        .get("backup")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let source = value
        .get("source")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if !valid_commit_destination_name(destination)
        || !valid_commit_backup_name(backup)
        || !valid_commit_source_name(source)
    {
        return Err(ImportError::Destination(
            "mod replacement journal is invalid",
        ));
    }
    Ok(Some((
        destination.to_owned(),
        backup.to_owned(),
        source.to_owned(),
    )))
}

fn lstat_or_none(path: &Path) -> Result<Option<fs::Metadata>, ImportError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn remove_generated_commit_dir(path: &Path) -> Result<(), ImportError> {
    let Some(metadata) = lstat_or_none(path)? else {
        return Ok(());
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(ImportError::Destination(
            "mod replacement staging path is unsafe",
        ));
    }
    fs::remove_dir_all(path).map_err(ImportError::Io)
}

fn recover_commit_journal(root: &Path, journal_path: &Path) -> Result<bool, ImportError> {
    let Some((destination_name, backup_name, source_name)) =
        read_commit_journal(journal_path, root)?
    else {
        return Ok(false);
    };
    let destination = root.join(&destination_name);
    let backup = root.join(&backup_name);
    let source = root.join(&source_name);
    let destination_state = lstat_or_none(&destination)?;
    let backup_state = lstat_or_none(&backup)?;

    match (destination_state, backup_state) {
        (Some(_), None) => {
            // The original was not moved, or publication plus backup cleanup
            // already completed. In both states the visible destination is the
            // commit result that must remain in place.
            remove_generated_commit_dir(&source)?;
        }
        (None, Some(metadata)) => {
            // The original was moved aside but the replacement was not
            // published. Restore the original before removing the intent.
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(ImportError::Destination("mod replacement backup is unsafe"));
            }
            fs::rename(&backup, &destination)?;
            remove_generated_commit_dir(&source)?;
        }
        (Some(_), Some(metadata)) => {
            // Publication completed before the crash. Retain the replacement
            // and remove the previous installation kept only for rollback.
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(ImportError::Destination("mod replacement backup is unsafe"));
            }
            remove_generated_commit_dir(&backup)?;
            remove_generated_commit_dir(&source)?;
        }
        (None, None) => {
            return Err(ImportError::Destination(
                "mod replacement journal has no recoverable tree",
            ));
        }
    }
    fs::remove_file(journal_path)?;
    Ok(true)
}

/// Recovers interrupted replacement commits in a packet root. Invalid or
/// inconsistent journals are left untouched instead of guessing which tree is
/// authoritative.
pub fn recover_interrupted_mod_commits(packet_root: &Path) -> Result<usize, ImportError> {
    let metadata = fs::symlink_metadata(packet_root).map_err(|_| ImportError::InvalidSource)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(ImportError::InvalidSource);
    }
    let mut recovered = 0;
    for entry in fs::read_dir(packet_root)? {
        let entry = entry?;
        let path = entry.path();
        if commit_journal_name(&path).is_none() {
            continue;
        }
        if recover_commit_journal(packet_root, &path).unwrap_or(false) {
            recovered += 1;
        }
    }
    Ok(recovered)
}

fn write_commit_journal(
    parent: &Path,
    source: &Path,
    destination: &Path,
    backup: &Path,
) -> Result<PathBuf, ImportError> {
    let source_name = source
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| valid_commit_source_name(value))
        .ok_or(ImportError::Destination(
            "mod replacement source name is invalid",
        ))?;
    let destination_name = destination
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| valid_commit_destination_name(value))
        .ok_or(ImportError::Destination(
            "mod replacement destination name is invalid",
        ))?;
    let backup_name = backup
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| valid_commit_backup_name(value))
        .ok_or(ImportError::Destination(
            "mod replacement backup name is invalid",
        ))?;
    let journal = parent.join(format!(
        "{COMMIT_JOURNAL_PREFIX}{}.json",
        uuid::Uuid::new_v4()
    ));
    deltamod_storage_domain::atomic_write_json(
        &journal,
        &serde_json::json!({
            "schemaVersion": 1,
            "destination": destination_name,
            "backup": backup_name,
            "source": source_name,
        }),
        false,
    )
    .map_err(|_| ImportError::Destination("mod replacement journal is unsafe"))?;
    Ok(journal)
}

fn commit(source: PathBuf, destination: &Path, replacing: bool) -> Result<(), ImportError> {
    commit_with_cleanup(source, destination, replacing, |path| {
        fs::remove_dir_all(path)
    })
}

fn commit_with_cleanup<F>(
    source: PathBuf,
    destination: &Path,
    replacing: bool,
    cleanup_backup: F,
) -> Result<(), ImportError>
where
    F: FnOnce(&Path) -> io::Result<()>,
{
    // The recovery state machine assumes replacement commits cannot interleave
    // inside the application. Keep only the rename critical section serialized.
    let _commit_guard = COMMIT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !replacing {
        return fs::rename(source, destination).map_err(ImportError::Io);
    }
    let parent = destination
        .parent()
        .ok_or(ImportError::Destination("destination has no parent"))?;
    let backup = Builder::new().prefix(".mod-backup-").tempdir_in(parent)?;
    fs::remove_dir(backup.path())?;
    let backup_path = backup.keep();
    let journal = write_commit_journal(parent, &source, destination, &backup_path)?;
    if let Err(error) = fs::rename(destination, &backup_path) {
        let _ = fs::remove_file(&journal);
        return Err(ImportError::Io(error));
    }
    if let Err(error) = fs::rename(&source, destination) {
        if fs::rename(&backup_path, destination).is_ok() {
            let _ = fs::remove_dir_all(source);
            let _ = fs::remove_file(&journal);
        }
        return Err(ImportError::Io(error));
    }

    // Publication already succeeded. Backup cleanup is best-effort so a
    // cleanup failure cannot be reported as an installation failure. Retain
    // the journal in that case so startup recovery can finish the cleanup.
    if cleanup_backup(&backup_path).is_ok() {
        let _ = fs::remove_file(&journal);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
