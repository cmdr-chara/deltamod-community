#![cfg(windows)]
//! Handle-relative cross-directory file and directory rename for Windows.
//!
//! Windows user mode has no `renameat2` equivalent, so moving a node between two
//! pinned directories without reopening attacker-influenceable pathnames requires
//! `NtSetInformationFile(FileRenameInformation)` with `RootDirectory` set to the
//! pinned destination directory. This crate is deliberately one of the few
//! workspace crates permitted to invoke Win32/NT APIs through `unsafe`; every
//! handle it returns is owned and no raw handle crosses the public boundary.
//!
//! The operation is fail-closed: names are validated as single ordinary
//! components, reparse points are never followed or moved, the destination is
//! never replaced, and any malformed native result aborts the rename.

use std::{
    error::Error,
    ffi::{c_void, OsStr},
    fmt, io,
    mem::size_of,
    os::windows::ffi::OsStrExt as _,
    os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
    path::Path,
    ptr,
};

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FileRenameInformation, NtCreateFile, NtSetInformationFile, FILE_OPEN, FILE_OPEN_REPARSE_POINT,
    FILE_RENAME_INFORMATION, FILE_SYNCHRONOUS_IO_NONALERT,
};
use windows_sys::Win32::Foundation::{
    HANDLE, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ADD_FILE,
    FILE_ADD_SUBDIRECTORY, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_TRAVERSE, SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

/// Failure from a cross-directory rename.
#[derive(Debug)]
pub enum CrossRenameError {
    /// A name or native result violates the single-component contract.
    Unsafe(&'static str),
    /// An ntdll operation returned a failing NTSTATUS.
    NtStatus(&'static str, i32),
    /// A Win32 query failed.
    Io(&'static str, io::Error),
}

impl fmt::Display for CrossRenameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsafe(reason) => write!(formatter, "unsafe rename input: {reason}"),
            Self::NtStatus(operation, status) => {
                write!(formatter, "{operation} failed with NTSTATUS 0{status:08x}")
            }
            Self::Io(operation, source) => write!(formatter, "{operation} failed: {source}"),
        }
    }
}

impl Error for CrossRenameError {}

fn valid_component(name: &OsStr) -> Result<Vec<u16>, CrossRenameError> {
    let units: Vec<u16> = name.encode_wide().collect();
    if units.is_empty() || units.len() > 255 {
        return Err(CrossRenameError::Unsafe("component length"));
    }
    // Reject separators, drive syntax, wildcard/NT-reserved characters and the
    // relative components so the name can never escape the pinned directory.
    const BACKSLASH: u16 = 0x5C;
    const SLASH: u16 = 0x2F;
    const COLON: u16 = 0x3A;
    const RESERVED: [u16; 7] = [0x2A, 0x3F, 0x22, 0x3C, 0x3E, 0x7C, 0];
    for unit in &units {
        if *unit <= 31
            || *unit == BACKSLASH
            || *unit == SLASH
            || *unit == COLON
            || RESERVED.contains(unit)
        {
            return Err(CrossRenameError::Unsafe("reserved character"));
        }
    }
    if units.iter().all(|unit| *unit == 0x2E) {
        return Err(CrossRenameError::Unsafe("relative component"));
    }
    Ok(units)
}

fn verbatim_units(path: &Path) -> Result<Vec<u16>, CrossRenameError> {
    let text = path.as_os_str().encode_wide().collect::<Vec<u16>>();
    if text.is_empty() {
        return Err(CrossRenameError::Unsafe("empty parent path"));
    }
    let mut units = Vec::with_capacity(text.len() + 8);
    const BSLASH: u16 = 0x5C;
    const QMARK: u16 = 0x3F;
    let prefixed = text.starts_with(&[BSLASH, BSLASH]);
    if prefixed {
        // UNC share: \\server\share -> \??\UNC\server\share
        for unit in [BSLASH, QMARK, QMARK, BSLASH, 0x55, 0x4E, 0x43, BSLASH] {
            units.push(unit);
        }
        units.extend_from_slice(&text[2..]);
    } else if text.starts_with(&[BSLASH, QMARK, QMARK, BSLASH]) {
        units.extend_from_slice(&text);
    } else {
        for unit in [BSLASH, QMARK, QMARK, BSLASH] {
            units.push(unit);
        }
        units.extend_from_slice(&text);
    }
    for unit in units.iter_mut() {
        if *unit == 0x2F {
            *unit = BSLASH;
        }
    }
    units.push(0);
    Ok(units)
}

const PARENT_ACCESS: u32 = FILE_LIST_DIRECTORY
    | FILE_ADD_FILE
    | FILE_ADD_SUBDIRECTORY
    | FILE_TRAVERSE
    | FILE_READ_ATTRIBUTES;

fn open_parent(path: &Path) -> Result<OwnedHandle, CrossRenameError> {
    let units = verbatim_units(path)?;
    let byte_len = u16::try_from((units.len() - 1) * 2)
        .map_err(|_| CrossRenameError::Unsafe("parent path length"))?;
    let unicode = UNICODE_STRING {
        Length: byte_len,
        MaximumLength: byte_len,
        Buffer: units.as_ptr().cast_mut(),
    };
    let object = OBJECT_ATTRIBUTES {
        Length: u32::try_from(size_of::<OBJECT_ATTRIBUTES>())
            .map_err(|_| CrossRenameError::Unsafe("object attributes"))?,
        RootDirectory: ptr::null_mut(),
        ObjectName: ptr::from_ref(&unicode),
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: ptr::null(),
        SecurityQualityOfService: ptr::null(),
    };
    let mut handle: HANDLE = ptr::null_mut();
    let mut status = IO_STATUS_BLOCK::default();
    // SAFETY: every descriptor points to initialized live stack storage for the
    // duration of the call; a successful handle is immediately owned.
    let result = unsafe {
        NtCreateFile(
            ptr::from_mut(&mut handle),
            PARENT_ACCESS | SYNCHRONIZE,
            ptr::from_ref(&object),
            ptr::from_mut(&mut status),
            ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            ptr::null(),
            0,
        )
    };
    if result < 0 {
        return Err(CrossRenameError::NtStatus("NtCreateFile(parent)", result));
    }
    // SAFETY: successful NtCreateFile returned a newly owned kernel handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle.cast()) };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `info` is fully initialized by the call for a valid handle.
    if unsafe {
        GetFileInformationByHandle(handle.as_raw_handle().cast(), ptr::from_mut(&mut info))
    } == 0
    {
        return Err(CrossRenameError::Io(
            "GetFileInformationByHandle(parent)",
            io::Error::last_os_error(),
        ));
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(CrossRenameError::Unsafe("parent is not a directory"));
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(CrossRenameError::Unsafe("parent is a reparse point"));
    }
    Ok(handle)
}

fn open_source(
    parent: &OwnedHandle,
    name: &[u16],
    require_directory: Option<bool>,
) -> Result<OwnedHandle, CrossRenameError> {
    let byte_len =
        u16::try_from(name.len() * 2).map_err(|_| CrossRenameError::Unsafe("filename length"))?;
    let unicode = UNICODE_STRING {
        Length: byte_len,
        MaximumLength: byte_len,
        Buffer: name.as_ptr().cast_mut(),
    };
    let object = OBJECT_ATTRIBUTES {
        Length: u32::try_from(size_of::<OBJECT_ATTRIBUTES>())
            .map_err(|_| CrossRenameError::Unsafe("object attributes"))?,
        RootDirectory: parent.as_raw_handle().cast(),
        ObjectName: ptr::from_ref(&unicode),
        Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        SecurityDescriptor: ptr::null(),
        SecurityQualityOfService: ptr::null(),
    };
    let mut handle: HANDLE = ptr::null_mut();
    let mut status = IO_STATUS_BLOCK::default();
    // SAFETY: same stack-lifetime reasoning as the parent open; DELETE access is
    // required for the rename and nothing writes through this handle.
    let result = unsafe {
        NtCreateFile(
            ptr::from_mut(&mut handle),
            DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            ptr::from_ref(&object),
            ptr::from_mut(&mut status),
            ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            ptr::null(),
            0,
        )
    };
    if result < 0 {
        return Err(CrossRenameError::NtStatus("NtCreateFile(source)", result));
    }
    // SAFETY: successful NtCreateFile returned a newly owned kernel handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle.cast()) };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `info` is fully initialized by the call for a valid handle.
    if unsafe {
        GetFileInformationByHandle(handle.as_raw_handle().cast(), ptr::from_mut(&mut info))
    } == 0
    {
        return Err(CrossRenameError::Io(
            "GetFileInformationByHandle(source)",
            io::Error::last_os_error(),
        ));
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(CrossRenameError::Unsafe("source is a reparse point"));
    }
    let is_directory = info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    match require_directory {
        Some(true) if !is_directory => {
            return Err(CrossRenameError::Unsafe("source is not a directory"));
        }
        Some(false) if is_directory => {
            return Err(CrossRenameError::Unsafe("source is not a regular file"));
        }
        _ => {}
    }
    Ok(handle)
}

fn rename_handle_noreplace(
    source: &OwnedHandle,
    destination_directory: &OwnedHandle,
    destination: &[u16],
) -> Result<(), CrossRenameError> {
    let name_bytes = destination
        .len()
        .checked_mul(2)
        .ok_or(CrossRenameError::Unsafe("rename filename length"))?;
    // Windows requires the buffer to contain the complete declared structure
    // plus the variable filename bytes.
    let total = size_of::<FILE_RENAME_INFORMATION>()
        .checked_add(name_bytes)
        .ok_or(CrossRenameError::Unsafe("rename information length"))?;
    let mut buffer = vec![0_usize; total.div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    // SAFETY: the aligned buffer has room for the fixed header and every unit.
    unsafe {
        ptr::write(info, FILE_RENAME_INFORMATION::default());
        (*info).Anonymous.ReplaceIfExists = false;
        (*info).RootDirectory = destination_directory.as_raw_handle().cast();
        (*info).FileNameLength =
            u32::try_from(name_bytes).map_err(|_| CrossRenameError::Unsafe("rename filename"))?;
        ptr::copy_nonoverlapping(
            destination.as_ptr(),
            ptr::addr_of_mut!((*info).FileName).cast::<u16>(),
            destination.len(),
        );
    }
    let mut status = IO_STATUS_BLOCK::default();
    // SAFETY: `buffer` is a valid variable-sized FILE_RENAME_INFORMATION, both
    // handles remain alive across the call, and the source was opened with
    // DELETE access. ReplaceIfExists is false, so an existing destination
    // fails closed instead of being overwritten.
    let result = unsafe {
        NtSetInformationFile(
            source.as_raw_handle().cast(),
            ptr::from_mut(&mut status),
            buffer.as_ptr().cast::<c_void>(),
            u32::try_from(total).map_err(|_| CrossRenameError::Unsafe("rename information"))?,
            FileRenameInformation,
        )
    };
    if result < 0 {
        return Err(CrossRenameError::NtStatus(
            "NtSetInformationFile(FileRenameInformation)",
            result,
        ));
    }
    Ok(())
}

/// Move `source_name` from `source_parent` into `target_parent` as `target_name`
/// without ever following or replacing links and without reopening the moving
/// node by its full pathname.
///
/// Both parents must be ordinary directories whose ancestors the caller holds
/// pinned against replacement (the no-delete sharing pins used by every other
/// mutation primitive). `require_directory` constrains the moving node kind:
/// `Some(true)` only directories, `Some(false)` only regular files, `None`
/// either. The rename never overwrites an existing destination.
///
/// # Errors
///
/// Fails closed on invalid names, reparse points, kind mismatches, existing
/// destinations, and every native error.
pub fn rename_across_directories_noreplace(
    source_parent: &Path,
    source_name: &OsStr,
    target_parent: &Path,
    target_name: &OsStr,
    require_directory: Option<bool>,
) -> Result<(), CrossRenameError> {
    let source_units = valid_component(source_name)?;
    let target_units = valid_component(target_name)?;
    let source_directory = open_parent(source_parent)?;
    let target_directory = open_parent(target_parent)?;
    let source = open_source(&source_directory, &source_units, require_directory)?;
    rename_handle_noreplace(&source, &target_directory, &target_units)
}
