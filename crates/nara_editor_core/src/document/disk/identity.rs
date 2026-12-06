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
#[repr(C)]
pub(in crate::document) struct FileIdentity {
    volume: u64,
    file_id: [u8; 16],
}

#[cfg(windows)]
impl FileIdentity {
    pub(super) fn read(file: &File) -> io::Result<Self> {
        use std::{ffi::c_void, mem::MaybeUninit, os::windows::io::AsRawHandle as _};

        const FILE_ID_INFO_CLASS: i32 = 18;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetFileInformationByHandleEx(
                file: *mut c_void,
                class: i32,
                output: *mut c_void,
                bytes: u32,
            ) -> i32;
        }
        let mut output = MaybeUninit::<Self>::uninit();
        // SAFETY: The handle stays open and the output buffer matches the FILE_ID_INFO layout.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FILE_ID_INFO_CLASS,
                output.as_mut_ptr().cast(),
                size_of::<Self>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: A successful FileIdInfo query initializes the full output structure.
        Ok(unsafe { output.assume_init() })
    }
}

pub(super) fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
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
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let mut options = OpenOptions::new();
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        options
    }
    #[cfg(unix)]
    {
        OpenOptions::new()
    }
}
