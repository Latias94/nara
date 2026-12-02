#[cfg(feature = "authoring")]
use std::io::Read;
use std::{fs::File, io};

use nara_core::vfs::DirAssetSource;

use crate::{AssetRecord, ProjectAssetDatabase, StableAssetId};

#[cfg(feature = "authoring")]
use crate::{AssetMeta, meta::MAX_META_BYTES};

use super::{AssetId, AssetPath, AssetSource, asset_id_path, check_root_dir, lookup_id};

/// A native development directory viewed through its project's stable-ID index.
///
/// The directory is rooted at the project. Reads use the registered path and the directory
/// source's confinement checks. Recreate the adapter with the updated index after discovery.
#[derive(Debug, Clone, Copy)]
pub struct ProjectAssetSource<'a> {
    directory: &'a DirAssetSource,
    database: &'a ProjectAssetDatabase,
}

#[cfg(feature = "authoring")]
pub(crate) fn open_indexed_source(
    directory: &DirAssetSource,
    record: &AssetRecord,
) -> io::Result<(File, AssetMeta)> {
    let root = ProjectAssetSource::open_indexed_root(directory)?;
    let (file, sidecar) = ProjectAssetSource::open_indexed_pair(&root, record.path().as_str())?;
    let meta = ProjectAssetSource::read_indexed_meta(sidecar, record.stable_id())?;
    Ok((file, meta))
}

impl<'a> ProjectAssetSource<'a> {
    #[must_use]
    pub const fn new(directory: &'a DirAssetSource, database: &'a ProjectAssetDatabase) -> Self {
        Self {
            directory,
            database,
        }
    }

    /// Opens the registered regular file for streaming or a caller-bounded read.
    pub fn open_asset(&self, id: AssetId) -> io::Result<File> {
        let record = self.record(id).ok_or(io::ErrorKind::NotFound)?;
        self.directory
            .open(&AssetPath::new(record.path().as_str())?)
    }

    pub(crate) fn record(&self, id: AssetId) -> Option<&'a AssetRecord> {
        self.database
            .record_for_stable_id(StableAssetId::from_uuid(id.as_uuid()))
    }

    #[cfg(feature = "authoring")]
    pub(crate) fn snapshot(&self) -> (DirAssetSource, ProjectAssetDatabase) {
        (self.directory.clone(), self.database.clone())
    }
}

#[cfg(feature = "authoring")]
impl ProjectAssetSource<'_> {
    /// Opens an indexed source without following links and verifies its scanned sidecar.
    pub fn open_verified_asset(&self, id: AssetId) -> io::Result<File> {
        let record = self.record(id).ok_or(io::ErrorKind::NotFound)?;
        let (file, meta) = open_indexed_source(self.directory, record)?;
        if record.meta() != Some(&meta) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "asset sidecar changed since scanning",
            ));
        }
        Ok(file)
    }

    pub(crate) fn open_indexed_root(directory: &DirAssetSource) -> io::Result<File> {
        native::open_root(directory.root())
    }

    // Each lookup starts from the last opened directory. The pair shares one parent handle.
    pub(crate) fn open_indexed_pair(root: &File, path: &str) -> io::Result<(File, File)> {
        let path = AssetPath::new(path)?;
        let (parents, name) = path
            .as_str()
            .rsplit_once('/')
            .unwrap_or(("", path.as_str()));
        let mut parent = None;
        for component in parents.split_terminator('/') {
            parent = Some(native::open_child(
                parent.as_ref().unwrap_or(root),
                component,
                true,
            )?);
        }
        let parent = parent.as_ref().unwrap_or(root);
        let file = native::open_child(parent, name, false)?;
        let sidecar = native::open_child(parent, &format!("{name}.meta"), false)?;
        Ok((file, sidecar))
    }

    pub(crate) fn read_indexed_meta(sidecar: File, id: StableAssetId) -> io::Result<AssetMeta> {
        let bytes = read_bounded(sidecar, MAX_META_BYTES as u64)?;
        let text = String::from_utf8(bytes).map_err(io::Error::other)?;
        let meta = AssetMeta::from_ron(text).map_err(io::Error::other)?;
        if meta.id() != id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "sidecar identity changed since discovery",
            ));
        }
        Ok(meta)
    }
}

#[cfg(all(feature = "authoring", unix))]
mod native {
    use std::{fs::File, io, path::Path};

    use rustix::fs::{Mode, OFlags, open, openat};

    const READ_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::CLOEXEC)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::NONBLOCK);

    pub(super) fn open_root(path: &Path) -> io::Result<File> {
        Ok(open(path, READ_FLAGS | OFlags::DIRECTORY, Mode::empty())?.into())
    }

    pub(super) fn open_child(parent: &File, name: &str, directory: bool) -> io::Result<File> {
        let flags = READ_FLAGS
            | if directory {
                OFlags::DIRECTORY
            } else {
                OFlags::empty()
            };
        let file = File::from(openat(parent, name, flags, Mode::empty())?);
        if !directory && !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular asset file",
            ));
        }
        Ok(file)
    }
}

#[cfg(all(feature = "authoring", windows))]
mod native {
    use std::{
        fs::{File, OpenOptions},
        io,
        mem::size_of,
        os::windows::{
            fs::{MetadataExt, OpenOptionsExt},
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        path::Path,
        ptr,
    };

    use windows_sys::{
        Wdk::{
            Foundation::OBJECT_ATTRIBUTES,
            Storage::FileSystem::{
                FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT,
                FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
            },
        },
        Win32::{
            Foundation::{
                INVALID_HANDLE_VALUE, OBJ_DONT_REPARSE, RtlNtStatusToDosError,
                STATUS_REPARSE_POINT_ENCOUNTERED, UNICODE_STRING,
            },
            Storage::FileSystem::{
                FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_READ_DATA,
                FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
                FILE_TYPE_DISK, GetFileType, SYNCHRONIZE,
            },
            System::IO::IO_STATUS_BLOCK,
        },
    };

    const DIRECTORY_ACCESS: u32 = FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
    const FILE_ACCESS: u32 = FILE_READ_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
    const SHARING: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

    pub(super) fn open_root(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .access_mode(DIRECTORY_ACCESS)
            .share_mode(SHARING)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        check_type(&file, true)?;
        Ok(file)
    }

    pub(super) fn open_child(parent: &File, name: &str, directory: bool) -> io::Result<File> {
        let mut wide: Vec<_> = name.encode_utf16().collect();
        let byte_len = u16::try_from(wide.len() * size_of::<u16>())
            .map_err(|_| io::ErrorKind::InvalidInput)?;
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
        let (access, kind) = if directory {
            (DIRECTORY_ACCESS, FILE_DIRECTORY_FILE)
        } else {
            (FILE_ACCESS, FILE_NON_DIRECTORY_FILE)
        };
        let mut handle = ptr::null_mut();
        let mut status_block = IO_STATUS_BLOCK::default();
        // SAFETY: The borrowed parent and the name and output buffers live through the call.
        // The name is one validated relative component. This synchronous call only opens files.
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                access,
                &attributes,
                &mut status_block,
                ptr::null(),
                0,
                SHARING,
                FILE_OPEN,
                kind | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                ptr::null(),
                0,
            )
        };
        if status == STATUS_REPARSE_POINT_ENCOUNTERED {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if status < 0 {
            // SAFETY: This conversion accepts any NTSTATUS value and borrows no memory.
            return Err(io::Error::from_raw_os_error(
                unsafe { RtlNtStatusToDosError(status) } as i32,
            ));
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
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        // SAFETY: This borrows a live file handle for the duration of the call.
        let disk_file = unsafe { GetFileType(file.as_raw_handle()) } == FILE_TYPE_DISK;
        let expected_type = if directory {
            metadata.is_dir()
        } else {
            metadata.is_file()
        };
        if !disk_file || !expected_type {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unexpected project asset file type",
            ));
        }
        Ok(())
    }
}

impl AssetSource for ProjectAssetSource<'_> {
    fn read_bytes(&self, path: &AssetPath) -> io::Result<Vec<u8>> {
        let record = lookup_id(path, |id| self.record(id))?;
        self.directory
            .read_bytes(&AssetPath::new(record.path().as_str())?)
    }

    fn exists(&self, path: &AssetPath) -> bool {
        path == &AssetPath::ROOT
            || lookup_id(path, Some)
                .and_then(|id| self.open_asset(id))
                .is_ok()
    }

    fn list_dir(&self, dir: &AssetPath) -> io::Result<Vec<AssetPath>> {
        check_root_dir(dir, |id| self.record(id))?;
        let mut paths: Vec<_> = self
            .database
            .records()
            .filter_map(|record| AssetId::try_from_uuid(record.stable_id().as_uuid()).ok())
            .map(asset_id_path)
            .collect();
        paths.sort_unstable();
        Ok(paths)
    }
}

#[cfg(feature = "authoring")]
pub(crate) fn read_bounded(file: File, limit: u64) -> io::Result<Vec<u8>> {
    let too_large = || {
        io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("asset exceeds {limit} bytes"),
        )
    };
    if file.metadata()?.len() > limit {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(too_large());
    }
    Ok(bytes)
}
