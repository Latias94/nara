use std::{
    fs::File,
    io,
    mem::{offset_of, size_of},
    os::windows::io::{AsRawHandle, RawHandle},
};

use windows_sys::{
    Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_OPEN, FILE_OPEN_IF, FILE_RENAME_INFORMATION, FILE_RENAME_POSIX_SEMANTICS,
        FILE_RENAME_REPLACE_IF_EXISTS, FileRenameInformationEx, NtSetInformationFile,
    },
    Win32::{
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, DELETE, FILE_DISPOSITION_FLAG_DELETE,
            FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO_EX, FILE_GENERIC_READ,
            FILE_GENERIC_WRITE, FILE_SHARE_DELETE, FileDispositionInfoEx,
            GetFileInformationByHandle, SetFileInformationByHandle,
        },
        System::IO::IO_STATUS_BLOCK,
    },
};

#[cfg(feature = "cook")]
use windows_sys::Win32::Storage::FileSystem::{
    FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES, SYNCHRONIZE,
};

use super::{SHARING, directory_access, open_child_with, status_error};
#[cfg(feature = "cook")]
use crate::source::directory::CacheEntry;
use crate::source::directory::CacheFileAccess;

pub(in crate::source::directory) fn create_dir(
    parent: &File,
    name: &str,
    _authored: bool,
) -> io::Result<File> {
    open_child_with(
        parent,
        name,
        directory_access(true),
        true,
        FILE_OPEN_IF,
        SHARING,
    )
}

pub(in crate::source::directory) fn cache_file(
    parent: &File,
    name: &str,
    access: CacheFileAccess,
) -> io::Result<File> {
    let (access, disposition, sharing) = match access {
        #[cfg(feature = "cook")]
        CacheFileAccess::Read => (FILE_GENERIC_READ, FILE_OPEN, SHARING),
        #[cfg(feature = "cook")]
        CacheFileAccess::Touch => (
            FILE_GENERIC_READ | FILE_WRITE_ATTRIBUTES,
            FILE_OPEN,
            SHARING,
        ),
        CacheFileAccess::Lock => (
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            FILE_OPEN_IF,
            SHARING & !FILE_SHARE_DELETE,
        ),
        CacheFileAccess::Stage | CacheFileAccess::PublicStage => (
            FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE,
            FILE_CREATE,
            SHARING,
        ),
    };
    open_child_with(parent, name, access, false, disposition, sharing)
}

pub(in crate::source::directory) fn open_publish_file(
    parent: &File,
    name: &str,
) -> io::Result<File> {
    open_child_with(
        parent,
        name,
        FILE_GENERIC_READ | DELETE,
        false,
        FILE_OPEN,
        SHARING,
    )
}

#[cfg(feature = "cook")]
pub(in crate::source::directory) fn cache_entry(
    parent: &File,
    name: &str,
) -> io::Result<CacheEntry> {
    let file = open_child_with(
        parent,
        name,
        FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        false,
        FILE_OPEN,
        SHARING,
    )?;
    entry(&file)
}

#[cfg(feature = "cook")]
fn entry(file: &File) -> io::Result<CacheEntry> {
    let metadata = file.metadata()?;
    Ok(CacheEntry {
        bytes: metadata.len(),
        modified: metadata.modified()?,
    })
}

#[cfg(feature = "cook")]
pub(in crate::source::directory) fn remove_cache_entry(
    parent: &File,
    name: &str,
    expected: CacheEntry,
    staging: bool,
) -> io::Result<bool> {
    let mut access = FILE_READ_ATTRIBUTES | DELETE | SYNCHRONIZE;
    if staging {
        access |= FILE_GENERIC_READ | FILE_GENERIC_WRITE;
    }
    let file = open_child_with(parent, name, access, false, FILE_OPEN, SHARING)?;
    if (staging && file.try_lock().is_err()) || entry(&file)? != expected {
        return Ok(false);
    }
    remove_staging(parent, &file, name)?;
    Ok(true)
}

pub(in crate::source::directory) fn remove_staging(
    _parent: &File,
    file: &File,
    _name: &str,
) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    };
    // SAFETY: The file handle is verified and the buffer matches FileDispositionInfoEx.
    let success = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfoEx,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(in crate::source::directory) fn publish_staging(
    parent: &File,
    file: &File,
    _staging: &str,
    name: &str,
    replace: bool,
) -> io::Result<()> {
    #[repr(C)]
    struct Rename {
        flags: u32,
        root: RawHandle,
        name_bytes: u32,
        name: [u16; 255],
    }
    const _: () =
        assert!(offset_of!(Rename, name) == offset_of!(FILE_RENAME_INFORMATION, FileName));

    let mut info = Rename {
        flags: if replace {
            FILE_RENAME_REPLACE_IF_EXISTS | FILE_RENAME_POSIX_SEMANTICS
        } else {
            0
        },
        root: parent.as_raw_handle(),
        name_bytes: 0,
        name: [0; 255],
    };
    for (index, unit) in name.encode_utf16().enumerate() {
        *info
            .name
            .get_mut(index)
            .ok_or(io::ErrorKind::InvalidInput)? = unit;
        info.name_bytes += size_of::<u16>() as u32;
    }
    let mut result = IO_STATUS_BLOCK::default();
    // SAFETY: Both handles and the aligned FILE_RENAME_INFORMATION buffer remain live through
    // the synchronous rename. The destination is one validated relative filename.
    let status = unsafe {
        NtSetInformationFile(
            file.as_raw_handle(),
            &mut result,
            (&raw const info).cast(),
            size_of::<Rename>() as u32,
            FileRenameInformationEx,
        )
    };
    if status < 0 {
        return Err(status_error(status));
    }
    Ok(())
}

pub(in crate::source::directory) fn single_link(file: &File) -> io::Result<bool> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The handle is live and the output buffer has the expected type and size.
    let success = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.nNumberOfLinks == 1)
}
