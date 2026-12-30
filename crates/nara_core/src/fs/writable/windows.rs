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
            FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_WRITE_ATTRIBUTES,
            FileDispositionInfoEx, GetFileInformationByHandle, SYNCHRONIZE,
            SetFileInformationByHandle,
        },
        System::IO::IO_STATUS_BLOCK,
    },
};

use super::{SHARING, directory_access, open_child_with, status_error};
use crate::fs::{FileAccess, FileEntry};

pub(in crate::fs) fn create_dir(parent: &File, name: &str, _authored: bool) -> io::Result<File> {
    open_child_with(
        parent,
        name,
        directory_access(true),
        true,
        FILE_OPEN_IF,
        SHARING,
    )
}

pub(in crate::fs) fn cache_file(parent: &File, name: &str, access: FileAccess) -> io::Result<File> {
    let (access, disposition, sharing) = match access {
        FileAccess::Read => (FILE_GENERIC_READ, FILE_OPEN, SHARING),
        FileAccess::Touch => (
            FILE_GENERIC_READ | FILE_WRITE_ATTRIBUTES,
            FILE_OPEN,
            SHARING,
        ),
        FileAccess::Lock => (
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            FILE_OPEN_IF,
            SHARING & !FILE_SHARE_DELETE,
        ),
        FileAccess::Stage | FileAccess::PublicStage => (
            FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE,
            FILE_CREATE,
            SHARING,
        ),
    };
    open_child_with(parent, name, access, false, disposition, sharing)
}

pub(in crate::fs) fn open_publish_file(parent: &File, name: &str) -> io::Result<File> {
    open_child_with(
        parent,
        name,
        FILE_GENERIC_READ | DELETE,
        false,
        FILE_OPEN,
        SHARING,
    )
}

pub(in crate::fs) fn cache_entry(parent: &File, name: &str) -> io::Result<FileEntry> {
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

fn entry(file: &File) -> io::Result<FileEntry> {
    let metadata = file.metadata()?;
    Ok(FileEntry {
        bytes: metadata.len(),
        modified: metadata.modified()?,
    })
}

pub(in crate::fs) fn remove_cache_entry(
    parent: &File,
    name: &str,
    expected: FileEntry,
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

pub(in crate::fs) fn verify_staging(parent: &File, file: &File, name: &str) -> io::Result<()> {
    let named = open_child_with(
        parent,
        name,
        FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        file.metadata()?.is_dir(),
        FILE_OPEN,
        SHARING,
    )?;
    if !crate::fs::same_file(&named, file)? {
        return Err(crate::fs::link_error());
    }
    Ok(())
}

pub(in crate::fs) fn remove_staging(parent: &File, file: &File, name: &str) -> io::Result<()> {
    verify_staging(parent, file, name)?;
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

pub(in crate::fs) fn publish_staging(
    parent: &File,
    file: &File,
    staging: &str,
    name: &str,
    replace: bool,
) -> io::Result<()> {
    verify_staging(parent, file, staging)?;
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

pub(in crate::fs) fn single_link(file: &File) -> io::Result<bool> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The handle is live and the output buffer has the expected type and size.
    let success = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.nNumberOfLinks == 1)
}

// Reserve the name through the last close. Use delete-pending without POSIX
// unlink so no successor can enter early, even on process termination.
#[cfg(feature = "journal-fs")]
pub(in crate::fs) fn journal_lock(parent: &File, name: &str) -> io::Result<File> {
    use windows_sys::Win32::Storage::FileSystem::{FILE_DISPOSITION_INFO, FileDispositionInfo};
    let lock = open_child_with(
        parent,
        name,
        DELETE | FILE_GENERIC_READ,
        false,
        FILE_OPEN_IF,
        0,
    )?;
    if !single_link(&lock)? || lock.metadata()?.len() != 0 {
        return Err(crate::fs::link_error());
    }
    let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // SAFETY: The exclusive file and correctly sized disposition remain live for the call.
    if unsafe {
        SetFileInformationByHandle(
            lock.as_raw_handle(),
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(lock)
}
