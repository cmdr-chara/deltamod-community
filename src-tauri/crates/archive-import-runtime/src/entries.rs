use super::publish::check_cancelled;
use super::{
    clone_file_at_start, ArchiveFormat, ArchiveSource, EntryKind, EntryPlan, ImportError,
    Inventory, Limits, COPY_BUFFER_BYTES,
};
use flate2::read::GzDecoder;
use sevenz_rust2::{Archive as SevenArchive, ArchiveReader as SevenReader, Password};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};

fn normalize_entry(name: &str, limits: Limits) -> Result<(PathBuf, String), ImportError> {
    if name.is_empty()
        || name.starts_with('/')
        || name.starts_with('\\')
        || name.chars().any(char::is_control)
    {
        return Err(ImportError::UnsafePath(name.into()));
    }
    let mut path = PathBuf::new();
    let mut folded = Vec::new();
    for component in name.split(['/', '\\']).filter(|value| !value.is_empty()) {
        let trimmed = component.trim_end_matches([' ', '.']);
        let stem = trimmed.split('.').next().unwrap_or_default();
        let reserved = matches!(
            stem.to_ascii_uppercase().as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        );
        if component == "."
            || component == ".."
            || trimmed != component
            || trimmed.is_empty()
            || component.contains(':')
            || reserved
        {
            return Err(ImportError::UnsafePath(name.into()));
        }
        path.push(component);
        folded.push(component.to_ascii_lowercase());
    }
    if folded.is_empty() || folded.len() > limits.max_depth {
        return Err(ImportError::UnsafePath(name.into()));
    }
    Ok((path, folded.join("/")))
}

fn finish_inventory(
    entries: Vec<EntryPlan>,
    archive_bytes: u64,
    limits: Limits,
) -> Result<Inventory, ImportError> {
    if entries.is_empty() || entries.len() > limits.max_entries {
        return Err(ImportError::Limit("archive entry count limit exceeded"));
    }
    let mut names = BTreeMap::<String, EntryKind>::new();
    let mut expanded = 0_u64;
    let mut files = 0_usize;
    for entry in &entries {
        if names.insert(entry.folded.clone(), entry.kind).is_some() {
            return Err(ImportError::DuplicatePath(entry.path.display().to_string()));
        }
        if entry.kind == EntryKind::File {
            let child_prefix = format!("{}/", entry.folded);
            if names.keys().any(|name| name.starts_with(&child_prefix)) {
                return Err(ImportError::DuplicatePath(entry.path.display().to_string()));
            }
        }
        let mut parent = entry.path.parent();
        while let Some(value) = parent.filter(|value| !value.as_os_str().is_empty()) {
            let key = value
                .to_string_lossy()
                .replace('\\', "/")
                .to_ascii_lowercase();
            if names.get(&key).is_some_and(|kind| *kind == EntryKind::File) {
                return Err(ImportError::DuplicatePath(entry.path.display().to_string()));
            }
            parent = value.parent();
        }
        if entry.kind == EntryKind::File {
            files += 1;
            if entry.size > limits.max_entry_bytes {
                return Err(ImportError::Limit("individual entry size limit exceeded"));
            }
            if entry.compressed == Some(0) && entry.size > 0 {
                return Err(ImportError::Limit("invalid compressed entry size"));
            }
            if entry
                .compressed
                .is_some_and(|size| size > 0 && entry.size / size.max(1) > limits.max_ratio)
            {
                return Err(ImportError::Limit(
                    "individual compression ratio limit exceeded",
                ));
            }
            expanded = expanded
                .checked_add(entry.size)
                .ok_or(ImportError::Limit("expanded size overflow"))?;
        }
    }
    if files == 0 || expanded > limits.max_expanded_bytes {
        return Err(ImportError::Limit("expanded archive size limit exceeded"));
    }
    if expanded / archive_bytes.max(1) > limits.max_ratio {
        return Err(ImportError::Limit(
            "archive compression ratio limit exceeded",
        ));
    }
    Ok(Inventory {
        entries,
        files,
        expanded,
    })
}

pub(super) fn inventory(
    archive: &ArchiveSource,
    format: ArchiveFormat,
    decoded_lzma: Option<&tempfile::NamedTempFile>,
    archive_bytes: u64,
    limits: Limits,
    cancelled: &impl Fn() -> bool,
) -> Result<Inventory, ImportError> {
    let entries = match format {
        ArchiveFormat::Zip => inventory_zip(archive, limits, cancelled)?,
        ArchiveFormat::TarGz => inventory_tar(
            GzDecoder::new(BufReader::new(clone_file_at_start(&archive.file)?)),
            limits,
            cancelled,
        )?,
        ArchiveFormat::TarLzma => {
            let decoded = decoded_lzma.ok_or(ImportError::Unsupported)?;
            inventory_tar(clone_file_at_start(decoded.as_file())?, limits, cancelled)?
        }
        ArchiveFormat::SevenZip => inventory_seven(archive, limits, cancelled)?,
    };
    finish_inventory(entries, archive_bytes, limits)
}

fn inventory_zip(
    archive_source: &ArchiveSource,
    limits: Limits,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<EntryPlan>, ImportError> {
    let mut archive = zip::ZipArchive::new(clone_file_at_start(&archive_source.file)?)
        .map_err(|error| ImportError::Format(error.to_string()))?;
    if archive.len() > limits.max_entries {
        return Err(ImportError::Limit("archive entry count limit exceeded"));
    }
    let mut entries = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        check_cancelled(cancelled)?;
        let file = archive
            .by_index(index)
            .map_err(|error| ImportError::Format(error.to_string()))?;
        let entry_name = file
            .name()
            .map_err(|error| ImportError::Format(error.to_string()))?;
        let (path, folded) = normalize_entry(&entry_name, limits)?;
        let mode = file.unix_mode().unwrap_or(0);
        let file_type = mode & 0o170000;
        let kind = if file.is_dir() || file_type == 0o040000 {
            EntryKind::Directory
        } else if file_type == 0 || file_type == 0o100000 {
            EntryKind::File
        } else {
            return Err(ImportError::EntryType(entry_name.to_string()));
        };
        entries.push(EntryPlan {
            path,
            folded,
            size: file.size(),
            compressed: Some(file.compressed_size()),
            kind,
        });
    }
    Ok(entries)
}

pub(crate) fn inventory_tar<R: Read>(
    reader: R,
    limits: Limits,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<EntryPlan>, ImportError> {
    let mut archive = tar::Archive::new(reader);
    let mut plans = Vec::new();
    for item in archive.entries()? {
        check_cancelled(cancelled)?;
        if plans.len() >= limits.max_entries {
            return Err(ImportError::Limit("archive entry count limit exceeded"));
        }
        let entry = item?;
        let raw = entry.path_bytes();
        let name = std::str::from_utf8(&raw)
            .map_err(|_| ImportError::UnsafePath("non-UTF-8 archive path".into()))?;
        let (path, folded) = normalize_entry(name, limits)?;
        let kind = if entry.header().entry_type().is_dir() {
            EntryKind::Directory
        } else if entry.header().entry_type().is_file() {
            EntryKind::File
        } else {
            return Err(ImportError::EntryType(name.into()));
        };
        plans.push(EntryPlan {
            path,
            folded,
            size: entry.size(),
            compressed: None,
            kind,
        });
    }
    Ok(plans)
}

fn inventory_seven(
    archive_source: &ArchiveSource,
    limits: Limits,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<EntryPlan>, ImportError> {
    let mut source = clone_file_at_start(&archive_source.file)?;
    let archive = SevenArchive::read(&mut source, &Password::empty())
        .map_err(|error| ImportError::Format(error.to_string()))?;
    if archive.files.len() > limits.max_entries {
        return Err(ImportError::Limit("archive entry count limit exceeded"));
    }
    validate_seven_block_ratios(&archive, limits, cancelled)?;
    archive
        .files
        .iter()
        .map(|entry| {
            check_cancelled(cancelled)?;
            let (path, folded) = normalize_entry(entry.name(), limits)?;
            if entry.is_anti_item()
                || entry.has_windows_attributes && entry.windows_attributes() & 0x400 != 0
            {
                return Err(ImportError::EntryType(entry.name().into()));
            }
            Ok(EntryPlan {
                path,
                folded,
                size: entry.size(),
                // A solid block shares compressed bytes among its members. The
                // reader assigns a packed size only to the first member; zero
                // on later members does not mean an invalid compressed stream.
                // Ratios are checked once per block above, including non-solid
                // single-file blocks. Individual expanded sizes remain bounded.
                compressed: None,
                kind: if entry.is_directory() {
                    EntryKind::Directory
                } else {
                    EntryKind::File
                },
            })
        })
        .collect()
}

fn validate_seven_block_ratios(
    archive: &SevenArchive,
    limits: Limits,
    cancelled: &impl Fn() -> bool,
) -> Result<(), ImportError> {
    let starts = archive.stream_map.block_first_pack_stream_index();
    if starts.len() != archive.blocks.len() {
        return Err(ImportError::Format("7z block stream map mismatch".into()));
    }
    for (index, block) in archive.blocks.iter().enumerate() {
        check_cancelled(cancelled)?;
        // Multiple packed streams can feed one block (for example BCJ2).
        // Count those bytes once, rather than once per extracted member.
        let end = starts
            .get(index + 1)
            .copied()
            .unwrap_or(archive.pack_sizes().len());
        let streams = archive
            .pack_sizes()
            .get(starts[index]..end)
            .filter(|streams| !streams.is_empty())
            .ok_or_else(|| ImportError::Format("7z block stream range is invalid".into()))?;
        let compressed = streams.iter().try_fold(0_u64, |total, size| {
            total
                .checked_add(*size)
                .ok_or(ImportError::Limit("compressed block size overflow"))
        })?;
        let expanded = block.get_unpack_size();
        if compressed == 0 && expanded > 0 {
            return Err(ImportError::Limit("invalid compressed block size"));
        }
        if u128::from(expanded) > u128::from(compressed) * u128::from(limits.max_ratio) {
            return Err(ImportError::Limit(
                "7z block compression ratio limit exceeded",
            ));
        }
    }
    Ok(())
}

pub(super) fn extract(
    archive: &ArchiveSource,
    format: ArchiveFormat,
    decoded_lzma: Option<&tempfile::NamedTempFile>,
    inventory: &Inventory,
    staging: &Path,
    limits: Limits,
    cancelled: &impl Fn() -> bool,
) -> Result<(), ImportError> {
    match format {
        ArchiveFormat::Zip => extract_zip(archive, inventory, staging, limits, cancelled),
        ArchiveFormat::TarGz => extract_tar(
            GzDecoder::new(BufReader::new(clone_file_at_start(&archive.file)?)),
            inventory,
            staging,
            limits,
            cancelled,
        ),
        ArchiveFormat::TarLzma => {
            let decoded = decoded_lzma.ok_or(ImportError::Unsupported)?;
            extract_tar(
                clone_file_at_start(decoded.as_file())?,
                inventory,
                staging,
                limits,
                cancelled,
            )
        }
        ArchiveFormat::SevenZip => extract_seven(archive, inventory, staging, limits, cancelled),
    }
}

fn prepare_destination(staging: &Path, plan: &EntryPlan) -> Result<Option<File>, ImportError> {
    let destination = staging.join(&plan.path);
    if plan.kind == EntryKind::Directory {
        fs::create_dir_all(destination)?;
        return Ok(None);
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map(Some)
        .map_err(ImportError::Io)
}

fn copy_bounded<R: Read + ?Sized>(
    reader: &mut R,
    writer: &mut File,
    expected: u64,
    limits: Limits,
    cancelled: &impl Fn() -> bool,
) -> Result<(), ImportError> {
    let mut buffer = [0_u8; COPY_BUFFER_BYTES];
    let mut written = 0_u64;
    loop {
        check_cancelled(cancelled)?;
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        written = written
            .checked_add(read as u64)
            .ok_or(ImportError::Limit("entry size overflow"))?;
        if written > expected || written > limits.max_entry_bytes {
            return Err(ImportError::Limit("entry exceeded its declared size"));
        }
        io::Write::write_all(writer, &buffer[..read])?;
    }
    if written != expected {
        return Err(ImportError::Format(
            "entry size did not match inventory".into(),
        ));
    }
    writer.sync_all()?;
    Ok(())
}

fn extract_zip(
    archive_source: &ArchiveSource,
    inventory: &Inventory,
    staging: &Path,
    limits: Limits,
    cancelled: &impl Fn() -> bool,
) -> Result<(), ImportError> {
    let mut archive = zip::ZipArchive::new(clone_file_at_start(&archive_source.file)?)
        .map_err(|error| ImportError::Format(error.to_string()))?;
    for (index, plan) in inventory.entries.iter().enumerate() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| ImportError::Format(error.to_string()))?;
        if let Some(mut output) = prepare_destination(staging, plan)? {
            copy_bounded(&mut entry, &mut output, plan.size, limits, cancelled)?;
        }
    }
    Ok(())
}

fn extract_tar<R: Read>(
    reader: R,
    inventory: &Inventory,
    staging: &Path,
    limits: Limits,
    cancelled: &impl Fn() -> bool,
) -> Result<(), ImportError> {
    let mut archive = tar::Archive::new(reader);
    for (item, plan) in archive.entries()?.zip(&inventory.entries) {
        let mut entry = item?;
        if let Some(mut output) = prepare_destination(staging, plan)? {
            copy_bounded(&mut entry, &mut output, plan.size, limits, cancelled)?;
        }
    }
    Ok(())
}

pub(crate) fn extract_seven(
    archive_source: &ArchiveSource,
    inventory: &Inventory,
    staging: &Path,
    limits: Limits,
    cancelled: &impl Fn() -> bool,
) -> Result<(), ImportError> {
    let mut plans = inventory
        .entries
        .iter()
        .map(|plan| (plan.folded.clone(), plan))
        .collect::<BTreeMap<_, _>>();
    let mut reader = SevenReader::new(
        clone_file_at_start(&archive_source.file)?,
        Password::empty(),
    )
    .map_err(|error| ImportError::Format(error.to_string()))?;
    reader
        .for_each_entries(|entry, stream| {
            let (_, folded) = normalize_entry(entry.name(), limits)
                .map_err(|error| sevenz_rust2::Error::Other(error.to_string().into()))?;
            let plan = plans
                .remove(&folded)
                .ok_or_else(|| sevenz_rust2::Error::Other("inventory mismatch".into()))?;
            if let Some(mut output) = prepare_destination(staging, plan)
                .map_err(|error| sevenz_rust2::Error::Other(error.to_string().into()))?
            {
                copy_bounded(stream, &mut output, plan.size, limits, cancelled)
                    .map_err(|error| sevenz_rust2::Error::Other(error.to_string().into()))?;
            }
            Ok(true)
        })
        .map_err(|error| ImportError::Format(error.to_string()))?;
    if !plans.is_empty() {
        return Err(ImportError::Format("7z inventory mismatch".into()));
    }
    Ok(())
}

pub(super) fn validate_tree(
    root: &Path,
    limits: Limits,
    cancelled: &impl Fn() -> bool,
) -> Result<(), ImportError> {
    let canonical_root = fs::canonicalize(root)?;
    let mut queue = vec![(canonical_root.clone(), 0_usize)];
    let mut folded = BTreeSet::new();
    let mut files = 0_usize;
    let mut bytes = 0_u64;
    while let Some((directory, depth)) = queue.pop() {
        check_cancelled(cancelled)?;
        for item in fs::read_dir(&directory)? {
            let entry = item?;
            let metadata = fs::symlink_metadata(entry.path())?;
            if metadata.file_type().is_symlink() {
                return Err(ImportError::EntryType(entry.path().display().to_string()));
            }
            let canonical = fs::canonicalize(entry.path())?;
            if !canonical.starts_with(&canonical_root) {
                return Err(ImportError::UnsafePath(entry.path().display().to_string()));
            }
            let relative = canonical
                .strip_prefix(&canonical_root)
                .map_err(|_| ImportError::UnsafePath(entry.path().display().to_string()))?;
            let key = relative
                .to_string_lossy()
                .replace('\\', "/")
                .to_ascii_lowercase();
            if !folded.insert(key) {
                return Err(ImportError::DuplicatePath(relative.display().to_string()));
            }
            if metadata.is_dir() {
                if depth + 1 > limits.max_depth {
                    return Err(ImportError::Limit("extracted tree depth limit exceeded"));
                }
                queue.push((canonical, depth + 1));
            } else if metadata.is_file() {
                files += 1;
                bytes = bytes
                    .checked_add(metadata.len())
                    .ok_or(ImportError::Limit("extracted tree size overflow"))?;
                if files > limits.max_entries || bytes > limits.max_expanded_bytes {
                    return Err(ImportError::Limit("extracted tree limit exceeded"));
                }
            } else {
                return Err(ImportError::EntryType(entry.path().display().to_string()));
            }
        }
    }
    Ok(())
}
