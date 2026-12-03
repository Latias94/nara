use std::{
    env,
    fs::{self, File, Metadata},
    io::{self, Read as _},
    path::{Path, PathBuf},
};

use nara_core::vfs::write_atomic;

use super::{
    SaveBackend, SaveCopy, SaveError, SaveLocation, SaveSlotName, SaveStore, is_portable_id, wire,
};

/// Stores save copies as `.nsav` and `.nsav.bak` files in a caller-controlled directory.
/// The directory and its ancestors must stay under the caller's control during access.
#[derive(Debug)]
pub struct FileSaveBackend {
    directory: PathBuf,
    pub(super) app_directory: Option<PathBuf>,
}

impl SaveStore<FileSaveBackend> {
    /// Uses the desktop platform's per-user data directory for the given application ID.
    ///
    /// IDs may contain ASCII letters, digits, underscores, hyphens, and interior dots.
    /// Windows device names are rejected on every platform. On iOS and Android, supply an
    /// app-container path with [`Self::in_dir`].
    pub fn for_app(app_id: &str) -> Result<Self, SaveError> {
        if !is_portable_id(app_id, b"_-.") {
            return Err(SaveError::InvalidAppId(app_id.to_owned()));
        }
        let app_directory = user_data_directory()
            .ok_or(SaveError::UserDataDirectoryUnavailable)?
            .join(app_id);
        Ok(Self::with_backend(FileSaveBackend {
            directory: app_directory.join("saves"),
            app_directory: Some(app_directory),
        }))
    }

    /// Uses a caller-supplied directory, creating it when the first save is written.
    #[must_use]
    pub fn in_dir(path: impl Into<PathBuf>) -> Self {
        Self::with_backend(FileSaveBackend::in_dir(path))
    }
}

impl FileSaveBackend {
    #[must_use]
    pub fn in_dir(path: impl Into<PathBuf>) -> Self {
        Self {
            directory: path.into().components().collect(),
            app_directory: None,
        }
    }

    fn path(&self, slot: SaveSlotName<'_>, copy: SaveCopy) -> PathBuf {
        self.directory.join(copy.file_name(slot))
    }

    fn prepare_directory(&self, create: bool) -> Result<(), SaveError> {
        let first = self.app_directory.as_deref().unwrap_or(&self.directory);
        if create && let Some(parent) = first.parent().filter(|path| !path.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|error| path_error(parent, error))?;
        }
        if let Some(app_directory) = &self.app_directory {
            check_directory(app_directory, create)?;
        }
        check_directory(&self.directory, create)
    }
}

impl SaveBackend for FileSaveBackend {
    fn read(&self, slot: SaveSlotName<'_>, copy: SaveCopy) -> Result<Vec<u8>, SaveError> {
        self.prepare_directory(false)?;
        let path = self.path(slot, copy);
        check_file_entry(&path)?;
        let mut file = File::open(&path).map_err(|error| path_error(&path, error))?;
        let metadata = file.metadata().map_err(|error| path_error(&path, error))?;
        check_regular_file(&path, &metadata)?;

        let corrupt = |reason| SaveError::Corrupt {
            path: SaveLocation::File(path.clone()),
            reason,
        };
        let size = usize::try_from(metadata.len())
            .ok()
            .filter(|&size| wire::valid_size(size))
            .ok_or_else(|| corrupt("file size is outside the NSAV limits"))?;
        let mut bytes = vec![0; size];
        match file.read_exact(&mut bytes) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(corrupt("file ended during the read"));
            }
            Err(error) => return Err(path_error(&path, error)),
        }
        if file
            .read(&mut [0])
            .map_err(|error| path_error(&path, error))?
            != 0
        {
            return Err(corrupt("unexpected bytes after the payload"));
        }
        Ok(bytes)
    }

    fn write_atomic(
        &self,
        slot: SaveSlotName<'_>,
        copy: SaveCopy,
        bytes: &[u8],
    ) -> Result<(), SaveError> {
        if bytes.len() > wire::MAX_SAVE_BYTES {
            return Err(SaveError::PayloadTooLarge(bytes.len() - wire::HEADER_BYTES));
        }
        self.prepare_directory(true)?;
        let path = self.path(slot, copy);
        check_file_entry(&path)?;
        write_atomic(&path, bytes).map_err(|error| path_error(&path, error))
    }

    fn remove(&self, slot: SaveSlotName<'_>, copy: SaveCopy) -> Result<(), SaveError> {
        match self.prepare_directory(false) {
            Err(SaveError::NotFound(_)) => return Ok(()),
            result => result?,
        }
        let path = self.path(slot, copy);
        check_file_entry(&path)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(path_error(&path, error)),
        }
    }

    fn check_replace(&self, slot: SaveSlotName<'_>, copy: SaveCopy) -> Result<(), SaveError> {
        self.prepare_directory(true)?;
        check_file_entry(&self.path(slot, copy))
    }

    fn location(&self, slot: SaveSlotName<'_>, copy: SaveCopy) -> SaveLocation {
        SaveLocation::File(self.path(slot, copy))
    }
}

fn user_data_directory() -> Option<PathBuf> {
    if cfg!(windows) {
        absolute_env_path("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        absolute_env_path("HOME").map(|home| home.join("Library/Application Support"))
    } else if cfg!(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )) {
        absolute_env_path("XDG_DATA_HOME")
            .or_else(|| absolute_env_path("HOME").map(|home| home.join(".local/share")))
    } else {
        None
    }
}

fn absolute_env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

fn check_directory(path: &Path, create: bool) -> Result<(), SaveError> {
    let metadata = match fs::symlink_metadata(path) {
        Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
            match fs::create_dir(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(path_error(path, error)),
            }
            fs::symlink_metadata(path)
        }
        result => result,
    }
    .map_err(|error| path_error(path, error))?;
    if !metadata.is_dir() || is_link(&metadata) {
        return Err(SaveError::UnsafePath(path.to_owned()));
    }
    Ok(())
}

fn check_file_entry(path: &Path) -> Result<(), SaveError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => check_regular_file(path, &metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(path_error(path, error)),
    }
}

fn check_regular_file(path: &Path, metadata: &Metadata) -> Result<(), SaveError> {
    if !metadata.is_file() || is_link(metadata) {
        return Err(SaveError::UnsafePath(path.to_owned()));
    }
    Ok(())
}

fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

fn path_error(path: &Path, source: io::Error) -> SaveError {
    if source.kind() == io::ErrorKind::NotFound {
        SaveError::NotFound(SaveLocation::File(path.to_owned()))
    } else {
        SaveError::Io {
            path: path.to_owned(),
            source,
        }
    }
}
