use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;

use thiserror::Error;

use crate::path_security::{validate_relative_path, CaseSensitivity};

const JS_MAX_SAFE_INTEGER: i128 = 9_007_199_254_740_991;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ArchiveLimits {
    pub max_files: usize,
    pub max_expanded_bytes: u64,
    pub max_archive_bytes: u64,
    pub max_depth: usize,
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        Self {
            max_files: 20_000,
            max_expanded_bytes: 4 * 1024 * 1024 * 1024,
            max_archive_bytes: 2 * 1024 * 1024 * 1024,
            max_depth: 32,
        }
    }
}

impl ArchiveLimits {
    pub fn try_from_signed(
        max_files: i128,
        max_expanded_bytes: i128,
        max_archive_bytes: i128,
        max_depth: i128,
    ) -> Result<Self, UnsafeArchiveError> {
        Ok(Self {
            max_files: usize::try_from(max_files).map_err(|_| UnsafeArchiveError::InvalidLimit)?,
            max_expanded_bytes: u64::try_from(max_expanded_bytes)
                .map_err(|_| UnsafeArchiveError::InvalidLimit)?,
            max_archive_bytes: u64::try_from(max_archive_bytes)
                .map_err(|_| UnsafeArchiveError::InvalidLimit)?,
            max_depth: usize::try_from(max_depth).map_err(|_| UnsafeArchiveError::InvalidLimit)?,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchiveEntry {
    pub name: String,
    pub size: i128,
    pub attributes: String,
}

impl ArchiveEntry {
    pub fn new(name: impl Into<String>, size: i128, attributes: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            size,
            attributes: attributes.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ArchiveInventory {
    pub file_count: usize,
    pub expanded_bytes: u64,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum UnsafeArchiveError {
    #[error("Invalid archive limit.")]
    InvalidLimit,
    #[error("The archive is empty or could not be listed.")]
    Empty,
    #[error("The archive contains too many entries.")]
    FileLimit,
    #[error("Unsafe archive entry path.")]
    UnsafePath,
    #[error("Archive entry exceeds the nesting limit.")]
    NestingLimit,
    #[error("The archive contains duplicate destination paths.")]
    DuplicatePath,
    #[error("Archive links are not allowed.")]
    LinkBlocked,
    #[error("Invalid archive entry size.")]
    InvalidSize,
    #[error("The archive expands beyond its byte limit.")]
    SizeLimit,
    #[error("Extracted path escaped staging.")]
    PathEscape,
    #[error("Unsupported extracted entry type.")]
    EntryType,
}

impl UnsafeArchiveError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidLimit => "ARCHIVE_INVALID_LIMIT",
            Self::Empty => "ARCHIVE_EMPTY",
            Self::FileLimit => "ARCHIVE_FILE_LIMIT",
            Self::UnsafePath => "ARCHIVE_UNSAFE_PATH",
            Self::NestingLimit => "ARCHIVE_NESTING_LIMIT",
            Self::DuplicatePath => "ARCHIVE_DUPLICATE_PATH",
            Self::LinkBlocked => "ARCHIVE_LINK_BLOCKED",
            Self::InvalidSize => "ARCHIVE_INVALID_SIZE",
            Self::SizeLimit => "ARCHIVE_SIZE_LIMIT",
            Self::PathEscape => "ARCHIVE_PATH_ESCAPE",
            Self::EntryType => "ARCHIVE_ENTRY_TYPE",
        }
    }
}

#[derive(Debug, Error)]
pub enum ExtractedTreeError {
    #[error(transparent)]
    Unsafe(#[from] UnsafeArchiveError),
    #[error("Extracted tree could not be read safely.")]
    Io(#[source] io::Error),
}

impl ExtractedTreeError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unsafe(error) => error.code(),
            Self::Io(_) => "ARCHIVE_IO_ERROR",
        }
    }
}

impl From<io::Error> for ExtractedTreeError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub fn validate_extracted_tree(
    root: &Path,
    limits: ArchiveLimits,
) -> Result<ArchiveInventory, ExtractedTreeError> {
    let root_metadata = fs::symlink_metadata(root)?;
    if root_metadata.file_type().is_symlink() || is_reparse_point(&root_metadata) {
        return Err(UnsafeArchiveError::LinkBlocked.into());
    }
    if !root_metadata.is_dir() {
        return Err(UnsafeArchiveError::EntryType.into());
    }

    let real_root = fs::canonicalize(root)?;
    let mut queue = vec![(root.to_path_buf(), 0_usize)];
    let mut file_count = 0_usize;
    let mut expanded_bytes = 0_u64;

    while let Some((directory, depth)) = queue.pop() {
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() || is_reparse_point(&metadata) {
                return Err(UnsafeArchiveError::LinkBlocked.into());
            }

            let canonical = fs::canonicalize(&path)?;
            if !crate::path_security::is_within(&real_root, &canonical, false) {
                return Err(UnsafeArchiveError::PathEscape.into());
            }

            if metadata.is_dir() {
                let child_depth = depth
                    .checked_add(1)
                    .ok_or(UnsafeArchiveError::NestingLimit)?;
                if child_depth > limits.max_depth {
                    return Err(UnsafeArchiveError::NestingLimit.into());
                }
                queue.push((path, child_depth));
            } else if metadata.is_file() {
                if link_count(&path, &metadata)? > 1 {
                    return Err(UnsafeArchiveError::LinkBlocked.into());
                }
                file_count = file_count
                    .checked_add(1)
                    .ok_or(UnsafeArchiveError::FileLimit)?;
                if file_count > limits.max_files {
                    return Err(UnsafeArchiveError::FileLimit.into());
                }
                expanded_bytes = expanded_bytes
                    .checked_add(metadata.len())
                    .ok_or(UnsafeArchiveError::SizeLimit)?;
                if expanded_bytes > limits.max_expanded_bytes {
                    return Err(UnsafeArchiveError::SizeLimit.into());
                }
            } else {
                return Err(UnsafeArchiveError::EntryType.into());
            }
        }
    }

    Ok(ArchiveInventory {
        file_count,
        expanded_bytes,
    })
}

#[cfg(unix)]
fn link_count(_path: &Path, metadata: &fs::Metadata) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(metadata.nlink())
}

#[cfg(windows)]
fn link_count(path: &Path, _metadata: &fs::Metadata) -> io::Result<u64> {
    use fence_windows::RootHandle;

    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing parent."))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("Missing name."))?;
    let root = RootHandle::open(parent).map_err(|error| io::Error::other(error.to_string()))?;
    let node = root
        .directory()
        .open_named_child(name)
        .map_err(|error| io::Error::other(error.to_string()))?;
    Ok(node.metadata().link_count.into())
}

#[cfg(not(any(unix, windows)))]
fn link_count(_path: &Path, _metadata: &fs::Metadata) -> io::Result<u64> {
    Ok(1)
}

#[cfg(windows)]
fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_metadata: &fs::Metadata) -> bool {
    false
}

pub fn validate_archive_entries(
    entries: &[ArchiveEntry],
    limits: ArchiveLimits,
) -> Result<ArchiveInventory, UnsafeArchiveError> {
    validate_archive_entries_with_case(entries, limits, CaseSensitivity::host())
}

pub fn validate_archive_entries_with_case(
    entries: &[ArchiveEntry],
    limits: ArchiveLimits,
    case_sensitivity: CaseSensitivity,
) -> Result<ArchiveInventory, UnsafeArchiveError> {
    if entries.is_empty() {
        return Err(UnsafeArchiveError::Empty);
    }
    if entries.len() > limits.max_files {
        return Err(UnsafeArchiveError::FileLimit);
    }

    let mut expanded_bytes = 0_u64;
    let mut seen = HashSet::new();
    for entry in entries {
        let normalized =
            validate_relative_path(&entry.name).map_err(|_| UnsafeArchiveError::UnsafePath)?;
        if normalized == std::path::Path::new(".")
            || normalized == std::path::Path::new(std::path::MAIN_SEPARATOR_STR)
        {
            return Err(UnsafeArchiveError::UnsafePath);
        }
        let depth = normalized.components().count();
        if depth > limits.max_depth {
            return Err(UnsafeArchiveError::NestingLimit);
        }

        let normalized = normalized.to_string_lossy().into_owned();
        let key = match case_sensitivity {
            CaseSensitivity::Sensitive => normalized,
            CaseSensitivity::Insensitive => normalized.to_lowercase(),
        };
        if !seen.insert(key) {
            return Err(UnsafeArchiveError::DuplicatePath);
        }

        let attributes = entry.attributes.to_lowercase();
        if entry.attributes.starts_with('l')
            || contains_link_attribute(&attributes, "symbolic")
            || contains_link_attribute(&attributes, "hard")
            || attributes.contains("reparse")
        {
            return Err(UnsafeArchiveError::LinkBlocked);
        }

        if entry.size > JS_MAX_SAFE_INTEGER {
            return Err(UnsafeArchiveError::InvalidSize);
        }
        let size = u64::try_from(entry.size).map_err(|_| UnsafeArchiveError::InvalidSize)?;
        expanded_bytes = expanded_bytes
            .checked_add(size)
            .ok_or(UnsafeArchiveError::SizeLimit)?;
        if expanded_bytes > limits.max_expanded_bytes {
            return Err(UnsafeArchiveError::SizeLimit);
        }
    }

    Ok(ArchiveInventory {
        file_count: entries.len(),
        expanded_bytes,
    })
}

fn contains_link_attribute(attributes: &str, kind: &str) -> bool {
    let mut remainder = attributes;
    while let Some(index) = remainder.find(kind) {
        let after_kind = &remainder[index + kind.len()..];
        let after_space = after_kind.trim_start_matches(char::is_whitespace);
        if after_space.starts_with("link") {
            return true;
        }
        remainder = after_kind;
    }
    false
}

#[cfg(test)]
mod tests;
