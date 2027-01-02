use std::{
    ffi::OsString,
    fs::{File, OpenOptions},
    io,
    mem::{offset_of, size_of},
    os::windows::{
        ffi::OsStringExt as _,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr,
};

use windows_sys::{
    Wdk::{
        Foundation::OBJECT_ATTRIBUTES,
        Storage::FileSystem::{
            FILE_DIRECTORY_FILE, FILE_DIRECTORY_INFORMATION, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
            FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT, FileDirectoryInformation,
            NtCreateFile, NtQueryDirectoryFile,
        },
    },
    Win32::{
        Foundation::{
            INVALID_HANDLE_VALUE, OBJ_DONT_REPARSE, RtlNtStatusToDosError, STATUS_NO_MORE_FILES,
            STATUS_NO_SUCH_FILE, STATUS_REPARSE_POINT_ENCOUNTERED, UNICODE_STRING,
        },
        Storage::FileSystem::{
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
            FILE_READ_DATA, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
            FileIdInfo, GetFileInformationByHandleEx, MoveFileW, SYNCHRONIZE,
        },
        System::IO::IO_STATUS_BLOCK,
    },
};

use super::{SafeDirEntry, link_error};
use crate::vfs::encode_wide_nul;

#[path = "writable/windows.rs"]
mod writable;
pub(super) use writable::*;

const SHARING: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

fn directory_access(list: bool) -> u32 {
    FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE | if list { FILE_LIST_DIRECTORY } else { 0 }
}

pub(super) fn open_root(path: &Path, list: bool) -> io::Result<File> {
    let path = super::base::strip_trailing_separators(path);
    let file = OpenOptions::new()
        .access_mode(directory_access(list))
        .share_mode(SHARING)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path.as_ref())?;
    check_type(&file, true)?;
    Ok(file)
}

pub(super) fn open_dir(parent: &File, name: &str, list: bool) -> io::Result<File> {
    open_child(parent, name, directory_access(list), true)
}

pub(super) fn open_file(parent: &File, name: &str) -> io::Result<File> {
    open_child(
        parent,
        name,
        FILE_READ_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        false,
    )
}

pub(super) fn publish_dir_noreplace(source: &Path, destination: &Path) -> io::Result<()> {
    let source = encode_wide_nul(source)?;
    let destination = encode_wide_nul(destination)?;
    // SAFETY: Both buffers are NUL-terminated and live until MoveFileW returns.
    if unsafe { MoveFileW(source.as_ptr(), destination.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn open_child(parent: &File, name: &str, access: u32, directory: bool) -> io::Result<File> {
    open_child_with(parent, name, access, directory, FILE_OPEN, SHARING)
}

fn open_child_with(
    parent: &File,
    name: &str,
    access: u32,
    directory: bool,
    disposition: u32,
    sharing: u32,
) -> io::Result<File> {
    let mut wide: Vec<_> = name.encode_utf16().collect();
    let byte_len =
        u16::try_from(wide.len() * size_of::<u16>()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let name = UNICODE_STRING {
        Length: byte_len,
        MaximumLength: byte_len,
        Buffer: wide.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.as_raw_handle(),
        ObjectName: &name,
        Attributes: OBJ_DONT_REPARSE,
        ..OBJECT_ATTRIBUTES::default()
    };
    let kind = if disposition == FILE_OPEN {
        0
    } else if directory {
        FILE_DIRECTORY_FILE
    } else {
        FILE_NON_DIRECTORY_FILE
    };
    let mut handle = ptr::null_mut();
    let mut status_block = IO_STATUS_BLOCK::default();
    // SAFETY: The borrowed parent, name, and output buffers live through this synchronous open.
    // The name is one validated relative component.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            access,
            &attributes,
            &mut status_block,
            ptr::null(),
            0,
            sharing,
            disposition,
            kind | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            ptr::null(),
            0,
        )
    };
    if status == STATUS_REPARSE_POINT_ENCOUNTERED {
        return Err(link_error());
    }
    if status < 0 {
        return Err(status_error(status));
    }
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::ErrorKind::InvalidData.into());
    }
    // SAFETY: A successful open returned a new handle which is now exclusively owned here.
    let file = File::from(unsafe { OwnedHandle::from_raw_handle(handle) });
    check_type(&file, directory)?;
    Ok(file)
}

fn check_type(file: &File, directory: bool) -> io::Result<()> {
    let metadata = file.metadata()?;
    if super::is_link(&metadata) {
        return Err(link_error());
    }
    let disk_file = crate::vfs::is_disk_file(file);
    let expected_type = if directory {
        metadata.is_dir()
    } else {
        metadata.is_file()
    };
    if !disk_file || !expected_type {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file or directory",
        ));
    }
    Ok(())
}

pub(super) fn visit_dir_entries(
    directory: &File,
    mut visit: impl FnMut(SafeDirEntry) -> io::Result<()>,
) -> io::Result<()> {
    #[repr(align(8))]
    struct DirectoryBuffer([u8; 8192]);

    let mut buffer = DirectoryBuffer([0; 8192]);
    let mut restart = true;
    loop {
        let mut result = IO_STATUS_BLOCK::default();
        // SAFETY: The directory was opened synchronously. The aligned buffer and result
        // block are writable for the entire call, with no event or callback registered.
        let status = unsafe {
            NtQueryDirectoryFile(
                directory.as_raw_handle(),
                ptr::null_mut(),
                None,
                ptr::null(),
                &mut result,
                buffer.0.as_mut_ptr().cast(),
                buffer.0.len() as u32,
                FileDirectoryInformation,
                0,
                ptr::null(),
                u8::from(restart),
            )
        };
        if status == STATUS_NO_MORE_FILES || (restart && status == STATUS_NO_SUCH_FILE) {
            return Ok(());
        }
        if status < 0 {
            return Err(status_error(status));
        }
        let records = buffer
            .0
            .get(..result.Information)
            .ok_or_else(invalid_directory_record)?;
        read_directory_records(records, &mut visit)?;
        restart = false;
    }
}

fn read_directory_records(
    mut records: &[u8],
    visit: &mut impl FnMut(SafeDirEntry) -> io::Result<()>,
) -> io::Result<()> {
    type Record = FILE_DIRECTORY_INFORMATION;
    const NAME_OFFSET: usize = offset_of!(Record, FileName);

    loop {
        let next = record_u32(records, offset_of!(Record, NextEntryOffset))? as usize;
        let record = if next == 0 {
            records
        } else {
            records.get(..next).ok_or_else(invalid_directory_record)?
        };
        let attributes = record_u32(record, offset_of!(Record, FileAttributes))?;
        let length = record_u32(record, offset_of!(Record, FileNameLength))? as usize;
        let name = record
            .get(NAME_OFFSET..)
            .and_then(|rest| rest.get(..length))
            .filter(|name| !name.is_empty() && name.len().is_multiple_of(size_of::<u16>()))
            .ok_or_else(invalid_directory_record)?;
        let wide: Vec<_> = name
            .as_chunks::<2>()
            .0
            .iter()
            .map(|unit| u16::from_ne_bytes([unit[0], unit[1]]))
            .collect();
        let dot = u16::from(b'.');
        if wide != [dot] && wide != [dot, dot] {
            visit(SafeDirEntry {
                name: OsString::from_wide(&wide),
                is_dir: attributes & FILE_ATTRIBUTE_DIRECTORY != 0
                    && attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                is_link: attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0,
            })?;
        }
        if next == 0 {
            return Ok(());
        }
        records = &records[next..];
    }
}

fn record_u32(record: &[u8], offset: usize) -> io::Result<u32> {
    record
        .get(offset..offset + size_of::<u32>())
        .and_then(|bytes| bytes.try_into().ok())
        .map(u32::from_ne_bytes)
        .ok_or_else(invalid_directory_record)
}

fn invalid_directory_record() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid directory enumeration record",
    )
}

fn status_error(status: i32) -> io::Error {
    // SAFETY: This conversion accepts any NTSTATUS value and borrows no memory.
    io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32)
}

pub(super) type FileId = (u64, [u8; 16]);

pub(super) fn open_nofollow_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    options
}

pub(super) fn directory_id(directory: &File) -> io::Result<FileId> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: The directory handle is live and the destination matches the FileIdInfo class.
    let success = unsafe {
        GetFileInformationByHandleEx(
            directory.as_raw_handle(),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
}

fn open_attributes(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(SHARING)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

pub(super) fn directory_id_at(path: &Path) -> io::Result<FileId> {
    directory_id(&open_attributes(path)?)
}

pub(super) fn case_sensitive(path: &Path) -> io::Result<bool> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_CASE_SENSITIVE_INFO, FileCaseSensitiveInfo,
    };
    let directory = open_attributes(path)?;
    let mut info = FILE_CASE_SENSITIVE_INFO::default();
    // SAFETY: The handle is live and the writable buffer matches the information class.
    let success = unsafe {
        GetFileInformationByHandleEx(
            directory.as_raw_handle(),
            FileCaseSensitiveInfo,
            (&mut info as *mut FILE_CASE_SENSITIVE_INFO).cast(),
            size_of::<FILE_CASE_SENSITIVE_INFO>() as u32,
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    const FILE_CS_FLAG_CASE_SENSITIVE_DIR: u32 = 1;
    Ok(info.Flags & FILE_CS_FLAG_CASE_SENSITIVE_DIR != 0)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::fs::SafeDir;

    #[test]
    fn read_dir_spans_multiple_nt_buffers_and_rescans_the_same_handle() {
        let dir = tempfile::tempdir().unwrap();
        let mut expected = Vec::new();
        for index in 0..220 {
            let name = format!("entry_{index:03}_long_filename_to_exceed_nt_directory_buffer.txt");
            fs::write(dir.path().join(&name), b"x").unwrap();
            expected.push(name);
        }
        expected.sort();

        let mut source = SafeDir::open_root(dir.path()).unwrap();
        for pass in 0..2 {
            let mut names: Vec<_> = source
                .read_dir()
                .unwrap()
                .into_iter()
                .map(|entry| {
                    assert!(!entry.is_dir);
                    entry.name.into_string().unwrap()
                })
                .collect();
            names.sort();
            assert_eq!(names, expected, "pass {pass}");
        }
    }
}
