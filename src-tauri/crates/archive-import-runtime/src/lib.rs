#![forbid(unsafe_code)]
#![warn(clippy::all)]

use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use tempfile::{Builder, TempDir};
use thiserror::Error;

mod entries;
mod raw_package;

use entries::{extract, inventory, validate_tree};

pub use raw_package::{RawPackage, RawPatch, RawPlan, MAX_CHAPTER, ROOT_DATA};

const COPY_BUFFER_BYTES: usize = 64 * 1024;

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
    archive: &Path,
    limit: u64,
    cancelled: &C,
) -> Result<tempfile::NamedTempFile, ImportError> {
    let decoded = tempfile::NamedTempFile::new()?;
    let mut writer = LimitedWriter {
        file: decoded.reopen()?,
        written: 0,
        limit,
        cancelled,
    };
    lzma_rs::lzma_decompress(&mut BufReader::new(File::open(archive)?), &mut writer).map_err(
        |error| {
            if cancelled() {
                ImportError::Cancelled
            } else {
                ImportError::Format(error.to_string())
            }
        },
    )?;
    writer.flush()?;
    Ok(decoded)
}

pub fn detect_format(path: &Path) -> Result<ArchiveFormat, ImportError> {
    let mut file = File::open(path)?;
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
    let source = fs::symlink_metadata(archive).map_err(|_| ImportError::InvalidSource)?;
    if !source.file_type().is_file()
        || source.file_type().is_symlink()
        || source.len() == 0
        || source.len() > limits.max_archive_bytes
    {
        return Err(ImportError::InvalidSource);
    }
    fs::create_dir_all(staging_parent)?;
    let parent_metadata = fs::symlink_metadata(staging_parent)?;
    if !parent_metadata.is_dir() || parent_metadata.file_type().is_symlink() {
        return Err(ImportError::Destination("archive staging parent is unsafe"));
    }
    let staging_parent = fs::canonicalize(staging_parent)?;
    let format = detect_format(archive)?;
    let inventory = inventory(archive, format, source.len(), limits, &cancelled)?;
    let source_after_inventory = fs::metadata(archive)?;
    if source_after_inventory.len() != source.len()
        || source_after_inventory.modified().ok() != source.modified().ok()
    {
        return Err(ImportError::InvalidSource);
    }
    let staging = Builder::new()
        .prefix(".mod-lifecycle-")
        .tempdir_in(staging_parent)?;
    extract(
        archive,
        format,
        &inventory,
        staging.path(),
        limits,
        &cancelled,
    )?;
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
    let source = fs::symlink_metadata(archive).map_err(|_| ImportError::InvalidSource)?;
    if !source.is_file()
        || source.file_type().is_symlink()
        || source.len() == 0
        || source.len() > limits.max_archive_bytes
    {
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
    let format = detect_format(archive)?;
    let inventory = inventory(archive, format, source.len(), limits, &cancelled)?;
    let after = fs::metadata(archive)?;
    if after.len() != source.len() || after.modified().ok() != source.modified().ok() {
        return Err(ImportError::InvalidSource);
    }
    let staging = Builder::new().prefix(".game-import-").tempdir_in(&parent)?;
    extract(
        archive,
        format,
        &inventory,
        staging.path(),
        limits,
        &cancelled,
    )?;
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
    let source = fs::symlink_metadata(archive).map_err(|_| ImportError::InvalidSource)?;
    if !source.is_file()
        || source.file_type().is_symlink()
        || source.len() == 0
        || source.len() > limits.max_archive_bytes
    {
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
    let format = detect_format(archive)?;
    let inventory = inventory(archive, format, source.len(), limits, &cancelled)?;
    let after = fs::metadata(archive)?;
    if after.len() != source.len() || after.modified().ok() != source.modified().ok() {
        return Err(ImportError::InvalidSource);
    }
    let staging = Builder::new()
        .prefix(".archive-extract-")
        .tempdir_in(&parent)?;
    extract(
        archive,
        format,
        &inventory,
        staging.path(),
        limits,
        &cancelled,
    )?;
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
    let source = fs::symlink_metadata(archive).map_err(|_| ImportError::InvalidSource)?;
    if !source.file_type().is_file() || source.file_type().is_symlink() {
        return Err(ImportError::InvalidSource);
    }
    if source.len() == 0 || source.len() > limits.max_archive_bytes {
        return Err(ImportError::Limit("compressed archive size limit exceeded"));
    }

    let format = detect_format(archive)?;
    let inventory = inventory(archive, format, source.len(), limits, &cancelled)?;
    let source_after_inventory = fs::metadata(archive)?;
    if source_after_inventory.len() != source.len()
        || source_after_inventory.modified().ok() != source.modified().ok()
    {
        return Err(ImportError::InvalidSource);
    }

    fs::create_dir_all(packet_root)?;
    let packet_root = fs::canonicalize(packet_root)?;
    let staging = Builder::new()
        .prefix(".mod-import-")
        .tempdir_in(&packet_root)?;
    extract(
        archive,
        format,
        &inventory,
        staging.path(),
        limits,
        &cancelled,
    )?;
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
    let identity = fs::read(&existing)
        .ok()
        .filter(|bytes| bytes.len() <= 64 * 1024)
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
    let text =
        fs::read_to_string(&path).map_err(|_| ImportError::Manifest("meta.toml is not UTF-8"))?;
    let mut value = toml::from_str::<toml::Value>(&text)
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
    fs::write(path, serialized)?;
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

fn json_to_toml(value: serde_json::Value) -> Result<toml::Value, ImportError> {
    match value {
        serde_json::Value::Null => Err(ImportError::Manifest("legacy JSON contains null")),
        serde_json::Value::Bool(value) => Ok(toml::Value::Boolean(value)),
        serde_json::Value::Number(value) => {
            if let Some(value) = value.as_i64() {
                Ok(toml::Value::Integer(value))
            } else if let Some(value) = value.as_u64() {
                i64::try_from(value)
                    .map(toml::Value::Integer)
                    .map_err(|_| ImportError::Manifest("legacy JSON integer is out of range"))
            } else {
                value
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .map(toml::Value::Float)
                    .ok_or(ImportError::Manifest(
                        "legacy JSON contains an invalid number",
                    ))
            }
        }
        serde_json::Value::String(value) => Ok(toml::Value::String(value)),
        serde_json::Value::Array(values) => values
            .into_iter()
            .map(json_to_toml)
            .collect::<Result<Vec<_>, _>>()
            .map(toml::Value::Array),
        serde_json::Value::Object(values) => values
            .into_iter()
            .map(|(key, value)| Ok((key, json_to_toml(value)?)))
            .collect::<Result<toml::map::Map<_, _>, ImportError>>()
            .map(toml::Value::Table),
    }
}

fn normalize_legacy_manifest(root: &Path, max_bytes: u64) -> Result<(), ImportError> {
    let json_path = root.join("meta.json");
    let wrapper_path = root.join("_deltamodInfo.json");
    let icon_path = root.join("icon.png");
    let wrapper_icon_path = root.join("_icon.png");
    let toml_path = root.join("meta.toml");
    // A canonical TOML manifest is authoritative. Leave any legacy JSON in
    // place so a package cannot accidentally have its identity replaced by a
    // stale sidecar.
    if toml_path.exists() {
        if !icon_path.exists() && wrapper_icon_path.exists() {
            fs::rename(wrapper_icon_path, icon_path)?;
        }
        return Ok(());
    }
    let source_path = if json_path.exists() {
        json_path.clone()
    } else if wrapper_path.exists() {
        wrapper_path
    } else {
        return Ok(());
    };
    let metadata = fs::metadata(&source_path)
        .map_err(|_| ImportError::Manifest("legacy meta.json is missing"))?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > max_bytes {
        return Err(ImportError::Manifest(
            "legacy meta.json has an invalid size",
        ));
    }
    let text = fs::read_to_string(&source_path)
        .map_err(|_| ImportError::Manifest("legacy meta.json is not UTF-8"))?;
    let mut value = serde_json::from_str::<serde_json::Value>(&text)
        .map_err(|_| ImportError::Manifest("legacy meta.json is invalid"))?;
    let color = if let Some(metadata) = value
        .get_mut("metadata")
        .and_then(serde_json::Value::as_object_mut)
    {
        let color = metadata.remove("color");
        if let Some(demo_mod) = metadata.remove("demoMod") {
            let demo_mod = demo_mod.as_bool().ok_or(ImportError::Manifest(
                "legacy metadata.demoMod must be boolean",
            ))?;
            if !metadata.contains_key("game") {
                metadata.insert(
                    "game".to_owned(),
                    serde_json::Value::String(if demo_mod {
                        "toby.deltarune.demo".to_owned()
                    } else {
                        "toby.deltarune".to_owned()
                    }),
                );
            }
        }
        color
    } else {
        None
    };
    if let (Some(color), Some(root)) = (color, value.as_object_mut()) {
        root.insert("color".to_owned(), color);
    }
    let toml = toml::to_string_pretty(&json_to_toml(value)?)
        .map_err(|_| ImportError::Manifest("legacy meta.json could not be converted"))?;
    if toml.len() as u64 > max_bytes {
        return Err(ImportError::Manifest("converted meta.toml is too large"));
    }
    // Keep conversion private and all-or-nothing. The temporary file is
    // removed by NamedTempFile on every error; persist_noclobber then gives
    // the canonical name without ever truncating an existing manifest.
    let mut output = tempfile::NamedTempFile::new_in(root)?;
    output.write_all(toml.as_bytes())?;
    output.as_file().sync_all()?;
    output
        .persist_noclobber(&toml_path)
        .map_err(|error| error.error)?;
    fs::remove_file(source_path)?;
    if !icon_path.exists() && wrapper_icon_path.exists() {
        fs::rename(wrapper_icon_path, icon_path)?;
    }
    Ok(())
}

fn read_manifest(root: &Path, max_bytes: u64) -> Result<Manifest, ImportError> {
    let toml_path = root.join("meta.toml");
    let json_path = root.join("meta.json");
    let legacy_path = root.join("_deltamodInfo.json");
    let value = if toml_path.exists() {
        let metadata = fs::metadata(&toml_path)
            .map_err(|_| ImportError::Manifest("root meta.toml is missing"))?;
        if !metadata.is_file() || metadata.len() == 0 || metadata.len() > max_bytes {
            return Err(ImportError::Manifest("meta.toml has an invalid size"));
        }
        let text = fs::read_to_string(&toml_path)
            .map_err(|_| ImportError::Manifest("meta.toml is not UTF-8"))?;
        toml::from_str::<toml::Value>(&text)
            .map_err(|_| ImportError::Manifest("meta.toml is invalid"))?
    } else {
        let path = if json_path.exists() {
            json_path
        } else {
            legacy_path
        };
        let metadata =
            fs::metadata(&path).map_err(|_| ImportError::Manifest("root meta.toml is missing"))?;
        if !metadata.is_file() || metadata.len() == 0 || metadata.len() > max_bytes {
            return Err(ImportError::Manifest(
                "legacy meta.json has an invalid size",
            ));
        }
        let text = fs::read_to_string(path)
            .map_err(|_| ImportError::Manifest("legacy meta.json is not UTF-8"))?;
        json_to_toml(
            serde_json::from_str::<serde_json::Value>(&text)
                .map_err(|_| ImportError::Manifest("legacy meta.json is invalid"))?,
        )?
    };
    let metadata = value
        .get("metadata")
        .and_then(toml::Value::as_table)
        .ok_or(ImportError::Manifest("metadata table is missing"))?;
    let package_id = metadata
        .get("packageID")
        .and_then(toml::Value::as_str)
        .ok_or(ImportError::Manifest("metadata.packageID is missing"))?;
    if package_id == "und.und.und"
        || package_id.is_empty()
        || package_id.len() > 128
        || !package_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        || package_id.starts_with('.')
        || package_id.ends_with('.')
    {
        return Err(ImportError::Manifest("metadata.packageID is unsafe"));
    }
    if !metadata.contains_key("game") && !metadata.contains_key("demoMod") {
        return Err(ImportError::Manifest("metadata.game is missing"));
    }
    Ok(Manifest {
        package_id: package_id.into(),
        version: metadata
            .get("version")
            .and_then(toml::Value::as_str)
            .map(str::to_owned),
    })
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
    if !replacing {
        return fs::rename(source, destination).map_err(ImportError::Io);
    }
    let parent = destination
        .parent()
        .ok_or(ImportError::Destination("destination has no parent"))?;
    let backup = Builder::new().prefix(".mod-backup-").tempdir_in(parent)?;
    fs::remove_dir(backup.path())?;
    let backup_path = backup.keep();
    fs::rename(destination, &backup_path)?;
    if let Err(error) = fs::rename(&source, destination) {
        let _ = fs::rename(&backup_path, destination);
        let _ = fs::remove_dir_all(source);
        return Err(ImportError::Io(error));
    }

    // Publication already succeeded. Backup cleanup is best-effort so a
    // cleanup failure cannot be reported as an installation failure.
    let _ = cleanup_backup(&backup_path);
    Ok(())
}

#[cfg(test)]
mod tests;
