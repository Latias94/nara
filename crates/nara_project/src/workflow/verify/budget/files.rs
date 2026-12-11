use std::{
    fs::File,
    io::{self, Read as _},
    path::{self, Path, PathBuf},
};

use nara_asset::source::{SourceDirectory, same_file};

use super::BudgetError;

pub(super) fn read_limited(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let file = open_regular(path)?;
    let too_large = || {
        io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("file exceeds {limit} bytes"),
        )
    };
    if file.metadata()?.len() > limit as u64 {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(too_large());
    }
    Ok(bytes)
}

#[cfg(unix)]
fn open_regular(path: &Path) -> io::Result<File> {
    use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt as _};

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("expected a regular file"));
    }
    Ok(file)
}

#[cfg(windows)]
fn open_regular(path: &Path) -> io::Result<File> {
    let path = path::absolute(path)?;
    verify_filesystem_path(&path)?;
    open_parent(&path)?.open_file(file_name(&path)?)
}

pub(in crate::workflow::verify) struct TraceDestination {
    path: PathBuf,
    entry: FileEntry,
    inputs: Vec<(PathBuf, FileEntry)>,
    archive: PathBuf,
}

struct FileEntry {
    directory: SourceDirectory,
    name: String,
    file: Option<File>,
}

impl TraceDestination {
    pub(super) fn open<'a>(
        destination: &Path,
        archive: &Path,
        inputs: impl IntoIterator<Item = &'a Path>,
    ) -> io::Result<Self> {
        let name = file_name(destination)?;
        if !destination
            .as_os_str()
            .as_encoded_bytes()
            .ends_with(name.as_bytes())
        {
            return Err(invalid("expected a trace filename"));
        }
        let path = path::absolute(destination)?;
        let entry = FileEntry::open(&path)?;
        let archive = path::absolute(archive)?;
        entry.protect_archive(&archive)?;
        let mut protected = Vec::new();
        for input in inputs {
            let input = path::absolute(input)?;
            let examined = FileEntry::resolve_input(&input)?;
            if entry.conflicts(&examined)? {
                return Err(invalid(format!(
                    "trace output would replace verification input {}",
                    input.display()
                )));
            }
            protected.push((input, examined));
        }
        Ok(Self {
            path,
            entry,
            inputs: protected,
            archive,
        })
    }

    pub(super) fn write(
        &self,
        write: impl FnOnce(&mut File) -> io::Result<()>,
        stop: &mut impl FnMut() -> bool,
    ) -> Result<(), BudgetError> {
        if stop() {
            return Err(BudgetError::Interrupted);
        }
        let failure = BudgetError::TraceWrite;
        let mut staged = self.entry.directory.stage_file(false).map_err(failure)?;
        write(staged.file()).map_err(failure)?;
        staged.file().sync_all().map_err(failure)?;
        if stop() {
            return Err(BudgetError::Interrupted);
        }
        self.revalidate().map_err(failure)?;
        staged
            .publish(&self.entry.name, self.entry.file.is_some())
            .map_err(failure)?;
        self.entry.directory.sync_entries().map_err(failure)
    }

    fn revalidate(&self) -> io::Result<()> {
        self.entry.protect_archive(&self.archive)?;
        for (path, initial) in &self.inputs {
            let current = FileEntry::resolve_input(path)?;
            if !initial.directory.is_same_directory(&current.directory)?
                || !same_optional(&initial.file, &current.file)?
                || self.entry.conflicts(&current)?
            {
                return Err(invalid(format!(
                    "verification input {} changed before trace publication",
                    path.display()
                )));
            }
        }
        let directory = &self.entry.directory;
        if !directory.is_same_directory(&open_parent(&self.path)?)? {
            return Err(invalid(
                "trace output directory changed during verification",
            ));
        }
        let file = open_optional(directory, &self.entry.name)?;
        if !same_optional(&self.entry.file, &file)? {
            return Err(invalid("trace output changed during verification"));
        }
        Ok(())
    }
}

impl FileEntry {
    fn protect_archive(&self, path: &Path) -> io::Result<()> {
        match Self::resolve_input(path) {
            Ok(entry) if self.conflicts(&entry)? => Err(invalid(format!(
                "trace output would replace the active archive {}",
                path.display()
            ))),
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn open(path: &Path) -> io::Result<Self> {
        let name = file_name(path)?.to_owned();
        let directory = open_parent(path)?;
        let file = open_optional(&directory, &name)?;
        Ok(Self {
            directory,
            name,
            file,
        })
    }

    fn resolve_input(path: &Path) -> io::Result<Self> {
        #[cfg(windows)]
        verify_filesystem_path(path)?;
        match path.canonicalize() {
            Ok(resolved) => Self::open(&resolved),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::open(path),
            Err(error) => Err(error),
        }
    }

    fn conflicts(&self, other: &Self) -> io::Result<bool> {
        if (self.name == other.name || cfg!(windows) && self.name.eq_ignore_ascii_case(&other.name))
            && self.directory.is_same_directory(&other.directory)?
        {
            return Ok(true);
        }
        match (&self.file, &other.file) {
            (Some(output), Some(input)) => same_file(output, input),
            _ => Ok(false),
        }
    }
}

fn open_parent(path: &Path) -> io::Result<SourceDirectory> {
    #[cfg(windows)]
    verify_filesystem_path(path)?;
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    SourceDirectory::open_root(&parent.canonicalize()?)
}

#[cfg(windows)]
fn verify_filesystem_path(path: &Path) -> io::Result<()> {
    use std::path::{Component, Prefix};

    if let Some(Component::Prefix(prefix)) = path.components().next() {
        match prefix.kind() {
            Prefix::Disk(_) | Prefix::VerbatimDisk(_) => return Ok(()),
            Prefix::UNC(_, share) | Prefix::VerbatimUNC(_, share)
                if !share.eq_ignore_ascii_case("pipe") && !share.eq_ignore_ascii_case("IPC$") =>
            {
                return Ok(());
            }
            _ => {}
        }
    }
    Err(invalid("expected a regular filesystem path"))
}

fn file_name(path: &Path) -> io::Result<&str> {
    path.file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("expected a portable filename"))
}

fn open_optional(directory: &SourceDirectory, name: &str) -> io::Result<Option<File>> {
    match directory.open_file(name) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn same_optional(left: &Option<File>, right: &Option<File>) -> io::Result<bool> {
    match (left, right) {
        (Some(left), Some(right)) => same_file(left, right),
        (None, None) => Ok(true),
        _ => Ok(false),
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
