use super::*;

pub(super) enum OpenChild {
    Present(SafeDir),
    Missing,
    Symlink,
    NotDir,
}

pub(super) enum LockProbe {
    Absent,
    Acquired(File),
    Busy,
    Symlink,
}

pub(super) fn is_link_io_error(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<LinkedEntry>())
}

pub(super) fn open_child_safe(parent: &SafeDir, name: &str) -> io::Result<OpenChild> {
    match parent.open_dir(name) {
        Ok(dir) => Ok(OpenChild::Present(dir)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(OpenChild::Missing),
        Err(error) if is_link_io_error(&error) => Ok(OpenChild::Symlink),
        Err(error) if error.kind() == io::ErrorKind::NotADirectory => Ok(OpenChild::NotDir),
        Err(error) => Err(error),
    }
}

pub(super) fn probe_lock(dir: &SafeDir, name: &str) -> io::Result<LockProbe> {
    let file = match dir.open_file(name) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(LockProbe::Absent),
        Err(error) if is_link_io_error(&error) => return Ok(LockProbe::Symlink),
        Err(error) => return Err(error),
    };
    lock_existing(file)
}

pub(super) fn create_lock(dir: &SafeDir, name: &str) -> io::Result<LockProbe> {
    match dir.lock_file(name) {
        Ok(file) => lock_existing(file),
        Err(e) if is_link_io_error(&e) => Ok(LockProbe::Symlink),
        Err(e) => Err(e),
    }
}
fn lock_existing(file: File) -> io::Result<LockProbe> {
    if !nara_core::fs::single_link(&file)? {
        return Ok(LockProbe::Symlink);
    }
    match file.try_lock() {
        Ok(()) => Ok(LockProbe::Acquired(file)),
        Err(TryLockError::WouldBlock) => Ok(LockProbe::Busy),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

pub(super) fn is_busy_error(error: &io::Error, scope: &str) -> bool {
    let common = matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::ResourceBusy | io::ErrorKind::ExecutableFileBusy
    );
    #[cfg(windows)]
    {
        let allow_busy_skip = matches!(scope, "run" | "shared-cache" | "gpu-cache");
        common
            || matches!(error.raw_os_error(), Some(32 | 33))
            || (allow_busy_skip && error.raw_os_error() == Some(5))
    }
    #[cfg(not(windows))]
    {
        let _ = scope;
        common
    }
}

pub(super) fn tools_lock(state: &SafeDir) -> io::Result<LockProbe> {
    let run = match open_child_safe(state, Layout::RUN_DIR)? {
        OpenChild::Present(dir) => dir,
        OpenChild::Missing => return Ok(LockProbe::Absent),
        _ => return Ok(LockProbe::Symlink),
    };
    match open_child_safe(&run, Layout::LOCKS_DIR)? {
        OpenChild::Present(dir) => probe_lock(&dir, Layout::TOOLS_LOCK_FILE),
        OpenChild::Missing => Ok(LockProbe::Absent),
        _ => Ok(LockProbe::Symlink),
    }
}

#[derive(Clone, Copy)]
pub(super) struct Snapshot {
    pub identity: nara_core::fs::FileIdentity,
    pub entry: FileEntry,
}
impl Snapshot {
    pub fn read(file: &File) -> io::Result<Self> {
        let meta = file.metadata()?;
        Ok(Self {
            identity: nara_core::fs::FileIdentity::of(file)?,
            entry: FileEntry {
                bytes: meta.len(),
                modified: meta.modified()?,
            },
        })
    }
    pub fn matches(self, file: &File) -> io::Result<bool> {
        let current = Self::read(file)?;
        Ok(self.entry == current.entry && self.identity == current.identity)
    }
}

pub(super) fn locks_unchanged(
    dir: &SafeDir,
    names: &[String],
    guards: &[File],
) -> io::Result<bool> {
    if names.len() != guards.len() {
        return Ok(false);
    }
    for (name, file) in names.iter().zip(guards) {
        if !nara_core::fs::same_file(file, &dir.open_file(name)?)? {
            return Ok(false);
        }
    }
    Ok(true)
}
