use std::{
    fs::{File, Metadata, OpenOptions},
    io,
};

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg(unix)]
pub(in crate::document) struct FileIdentity(u64, u64);

#[cfg(unix)]
impl FileIdentity {
    pub(super) fn read(file: &File) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt as _;
        let metadata = file.metadata()?;
        Ok(Self(metadata.dev(), metadata.ino()))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg(windows)]
pub(in crate::document) struct FileIdentity {
    volume: u64,
    file_id: [u8; 16],
}

#[cfg(windows)]
impl FileIdentity {
    pub(super) fn read(file: &File) -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx,
        };

        let mut output = FILE_ID_INFO::default();
        // SAFETY: The handle stays open and the output buffer matches the FILE_ID_INFO layout.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                (&mut output as *mut FILE_ID_INFO).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            volume: output.VolumeSerialNumber,
            file_id: output.FileId.Identifier,
        })
    }
}

pub(super) fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(unix)]
    {
        metadata.is_symlink()
    }
}

pub(super) fn open_options() -> OpenOptions {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        let mut options = OpenOptions::new();
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        options
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut options = OpenOptions::new();
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        options
    }
}
