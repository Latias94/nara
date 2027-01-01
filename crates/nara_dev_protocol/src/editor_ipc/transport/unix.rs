use std::{
    ffi::{CStr, CString},
    fs::{self, DirBuilder, File, OpenOptions},
    io,
    mem::offset_of,
    os::{
        fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd},
        unix::{
            ffi::OsStrExt as _,
            fs::{DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    time::Instant,
};

pub(super) struct PrivateDirectory {
    path: PathBuf,
    file: File,
}

impl PrivateDirectory {
    pub(super) fn open(path: PathBuf, create: bool) -> io::Result<Self> {
        if create
            && let Err(error) = DirBuilder::new().mode(0o700).create(&path)
            && error.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(error);
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        verify_private(&file, true)?;
        Ok(Self { path, file })
    }

    pub(super) fn open_file(&self, name: &str) -> io::Result<File> {
        let file = self.open_relative(&CString::new(name)?, libc::O_RDONLY)?;
        verify_private(&file, false)?;
        Ok(file)
    }

    pub(super) fn create_file(&self, name: &str) -> io::Result<File> {
        let name = CString::new(name)?;
        let file = self.open_relative(&name, libc::O_RDWR | libc::O_CREAT | libc::O_EXCL)?;
        if let Err(error) = verify_private(&file, false) {
            let _ = remove_relative(&self.file, &name);
            return Err(error);
        }
        Ok(file)
    }

    fn open_relative(&self, name: &CStr, flags: libc::c_int) -> io::Result<File> {
        // SAFETY: The name is NUL-terminated, the directory fd is live, and new files get mode 0600.
        let raw = unsafe {
            libc::openat(
                self.file.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                0o600_u32,
            )
        };
        owned_fd(raw).map(File::from)
    }

    pub(super) fn replace(&self, from: &str, to: &str) -> io::Result<()> {
        let from = CString::new(from)?;
        let to = CString::new(to)?;
        let directory = self.file.as_raw_fd();
        // SAFETY: The names are NUL-terminated and relative to the same live directory.
        status(unsafe { libc::renameat(directory, from.as_ptr(), directory, to.as_ptr()) })
    }

    pub(super) fn remove(&self, name: &str) -> io::Result<()> {
        remove_relative(&self.file, &CString::new(name)?)
    }

    pub(super) fn sync_entries(&self) -> io::Result<()> {
        self.file.sync_all()
    }

    pub(super) fn socket_path(&self, nonce: &str) -> PathBuf {
        self.path.join(socket_name(nonce))
    }

    pub(super) fn bind_socket(&self, nonce: &str) -> io::Result<(UnixListener, SocketFile)> {
        let name = socket_name(nonce);
        let directory = self.file.try_clone()?;
        let listener = UnixListener::bind(self.path.join(&name))?;
        let socket = SocketFile {
            directory,
            name: CString::new(name)?,
        };
        listener.set_nonblocking(true)?;
        Ok((listener, socket))
    }
}

fn socket_name(nonce: &str) -> String {
    format!("{nonce}.sock")
}

pub(super) struct SocketFile {
    directory: File,
    name: CString,
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        let _ = remove_relative(&self.directory, &self.name);
    }
}

fn remove_relative(directory: &File, name: &CStr) -> io::Result<()> {
    // SAFETY: The name is NUL-terminated and relative to the live directory.
    status(unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) })
}

fn verify_private(file: &File, directory: bool) -> io::Result<()> {
    let metadata = file.metadata()?;
    let mode = if directory { 0o700 } else { 0o600 };
    let kind_matches = if directory {
        metadata.is_dir()
    } else {
        metadata.is_file()
    };
    if !kind_matches || metadata.uid() != effective_uid() || metadata.mode() & 0o7777 != mode {
        return Err(not_private());
    }
    #[cfg(target_os = "macos")]
    verify_no_extended_acl(file)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn verify_no_extended_acl(file: &File) -> io::Result<()> {
    const ACL_TYPE_EXTENDED: libc::c_int = 0x100;
    unsafe extern "C" {
        fn acl_get_fd_np(fd: libc::c_int, acl_type: libc::c_int) -> *mut libc::c_void;
        fn acl_free(acl: *mut libc::c_void) -> libc::c_int;
    }

    // SAFETY: The live file descriptor identifies the same object checked for POSIX permissions.
    let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        let error = io::Error::last_os_error();
        return if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENOATTR)) {
            Ok(())
        } else {
            Err(error)
        };
    }
    // SAFETY: A non-null ACL is owned here after a successful acl_get_fd_np call.
    unsafe { acl_free(acl) };
    Err(not_private())
}

fn not_private() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "control path or peer requires current-user ownership and private permissions",
    )
}

pub(super) fn socket_path_fits(path: &Path) -> bool {
    path.as_os_str().len()
        < size_of::<libc::sockaddr_un>() - offset_of!(libc::sockaddr_un, sun_path)
}

pub(super) fn connect_socket(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_socket() || metadata.uid() != effective_uid() {
        return Err(not_private());
    }

    let bytes = path.as_os_str().as_bytes();
    // SAFETY: sockaddr_un contains only integers and a byte array.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let length = offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    #[cfg(target_os = "macos")]
    {
        address.sun_len = length as u8;
    }
    for (destination, &source) in address.sun_path.iter_mut().zip(bytes) {
        *destination = source as libc::c_char;
    }

    #[cfg(target_os = "linux")]
    let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(target_os = "macos")]
    let kind = libc::SOCK_STREAM;
    // SAFETY: The socket arguments are plain integers and success transfers a new descriptor.
    let fd = owned_fd(unsafe { libc::socket(libc::AF_UNIX, kind, 0) })?;
    #[cfg(target_os = "macos")]
    {
        // SAFETY: F_SETFD takes an integer flag on a live descriptor.
        status(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
        let enabled: libc::c_int = 1;
        // SAFETY: The option reads one initialized integer and the socket is live.
        status(unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&raw const enabled).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        })?;
    }
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(true)?;
    // SAFETY: The address is initialized up to and including the terminating NUL.
    let result = unsafe {
        libc::connect(
            stream.as_raw_fd(),
            (&raw const address).cast(),
            length as libc::socklen_t,
        )
    };
    if result != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINPROGRESS)
            && error.kind() != io::ErrorKind::Interrupted
        {
            return Err(error);
        }
        wait_for_connect(&stream, deadline)?;
    }
    verify_peer(&stream)?;
    stream.set_nonblocking(false)?;
    Ok(stream)
}

fn wait_for_connect(stream: &UnixStream, deadline: Instant) -> io::Result<()> {
    let mut pollfd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let millis = wait.as_millis().clamp(1, i32::MAX as u128) as i32;
        // SAFETY: The single pollfd is initialized and writable throughout the call.
        match unsafe { libc::poll(&mut pollfd, 1, millis) } {
            0 => continue,
            result if result > 0 => {
                if let Some(error) = stream.take_error()? {
                    return Err(error);
                }
                if pollfd.revents & libc::POLLOUT == 0
                    || pollfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
                {
                    return Err(io::ErrorKind::NotConnected.into());
                }
                return Ok(());
            }
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

pub(super) fn verify_peer(stream: &UnixStream) -> io::Result<()> {
    if peer_uid(stream)? != effective_uid() {
        return Err(not_private());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> io::Result<libc::uid_t> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: SO_PEERCRED writes at most `length` bytes into the initialized ucred buffer.
    status(unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &mut length,
        )
    })?;
    if length as usize != size_of::<libc::ucred>() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(credentials.uid)
}

#[cfg(target_os = "macos")]
fn peer_uid(stream: &UnixStream) -> io::Result<libc::uid_t> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: The connected descriptor is live and both output integers are writable.
    status(unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) })?;
    Ok(uid)
}

fn effective_uid() -> libc::uid_t {
    // SAFETY: geteuid has no arguments or preconditions.
    unsafe { libc::geteuid() }
}

fn owned_fd(fd: RawFd) -> io::Result<OwnedFd> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The caller transfers a fresh descriptor from a successful open or socket call.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn status(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
