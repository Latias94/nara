use std::{
    ffi::{CStr, CString, c_char, c_int, c_short, c_uint, c_void},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read as _},
    os::{
        fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd},
        unix::{
            ffi::OsStrExt as _,
            fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    time::Instant,
};

// open(2) flags differ between Darwin and Linux and between Linux architectures.
#[cfg(target_os = "linux")]
mod flags {
    #[cfg(any(
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "powerpc",
        target_arch = "powerpc64"
    ))]
    pub(super) const O_NOFOLLOW: i32 = 0x8000;
    #[cfg(not(any(
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "powerpc",
        target_arch = "powerpc64",
        target_arch = "sparc",
        target_arch = "sparc64"
    )))]
    pub(super) const O_NOFOLLOW: i32 = 0x20000;
    #[cfg(any(target_arch = "sparc", target_arch = "sparc64"))]
    pub(super) const O_NOFOLLOW: i32 = 0x40000;
    pub(super) const O_DIRECTORY: i32 = O_NOFOLLOW >> 1;

    #[cfg(not(any(
        target_arch = "mips",
        target_arch = "mips64",
        target_arch = "mips32r6",
        target_arch = "mips64r6",
        target_arch = "sparc",
        target_arch = "sparc64"
    )))]
    const OPEN_FLAGS: (i32, i32, i32, i32) = (0x40, 0x80, 0x800, 0x80000);
    #[cfg(any(
        target_arch = "mips",
        target_arch = "mips64",
        target_arch = "mips32r6",
        target_arch = "mips64r6"
    ))]
    const OPEN_FLAGS: (i32, i32, i32, i32) = (0x100, 0x400, 0x80, 0x80000);
    #[cfg(any(target_arch = "sparc", target_arch = "sparc64"))]
    const OPEN_FLAGS: (i32, i32, i32, i32) = (0x200, 0x800, 0x4000, 0x400000);
    pub(super) const O_CREAT: i32 = OPEN_FLAGS.0;
    pub(super) const O_EXCL: i32 = OPEN_FLAGS.1;
    pub(super) const O_NONBLOCK: i32 = OPEN_FLAGS.2;
    pub(super) const O_CLOEXEC: i32 = OPEN_FLAGS.3;
}

#[cfg(target_os = "macos")]
mod flags {
    pub(super) const O_CREAT: i32 = 0x200;
    pub(super) const O_EXCL: i32 = 0x800;
    pub(super) const O_NONBLOCK: i32 = 0x4;
    pub(super) const O_CLOEXEC: i32 = 0x0100_0000;
    pub(super) const O_DIRECTORY: i32 = 0x0010_0000;
    pub(super) const O_NOFOLLOW: i32 = 0x100;
}

use flags::{O_CLOEXEC, O_CREAT, O_DIRECTORY, O_EXCL, O_NOFOLLOW, O_NONBLOCK};

const O_RDWR: c_int = 2;
const AF_UNIX: u8 = 1;
#[cfg(not(any(
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "mips32r6",
    target_arch = "mips64r6"
)))]
const SOCK_STREAM: c_int = 1;
#[cfg(any(
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "mips32r6",
    target_arch = "mips64r6"
))]
const SOCK_STREAM: c_int = 2;
#[cfg(target_os = "macos")]
const EINPROGRESS: c_int = 36;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "sparc", target_arch = "sparc64")
))]
const EINPROGRESS: c_int = 36;
#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "mips",
        target_arch = "mips64",
        target_arch = "mips32r6",
        target_arch = "mips64r6"
    )
))]
const EINPROGRESS: c_int = 150;
#[cfg(all(
    target_os = "linux",
    not(any(
        target_arch = "sparc",
        target_arch = "sparc64",
        target_arch = "mips",
        target_arch = "mips64",
        target_arch = "mips32r6",
        target_arch = "mips64r6"
    ))
))]
const EINPROGRESS: c_int = 115;
const POLLOUT: c_short = 4;
#[cfg(target_os = "linux")]
const SOCKET_PATH_BYTES: usize = 108;
#[cfg(target_os = "macos")]
const SOCKET_PATH_BYTES: usize = 104;
#[cfg(target_os = "linux")]
type PollCount = std::ffi::c_ulong;
#[cfg(target_os = "macos")]
type PollCount = c_uint;

#[repr(C)]
struct UnixAddress {
    #[cfg(target_os = "macos")]
    length: u8,
    #[cfg(target_os = "macos")]
    family: u8,
    #[cfg(target_os = "linux")]
    family: u16,
    path: [u8; SOCKET_PATH_BYTES],
}

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

unsafe extern "C" {
    fn geteuid() -> c_uint;
    fn openat(dir: c_int, path: *const c_char, flags: c_int, ...) -> c_int;
    fn renameat(old_dir: c_int, old: *const c_char, new_dir: c_int, new: *const c_char) -> c_int;
    fn unlinkat(dir: c_int, path: *const c_char, flags: c_int) -> c_int;
    fn socket(domain: c_int, kind: c_int, protocol: c_int) -> c_int;
    fn connect(fd: c_int, address: *const UnixAddress, length: c_uint) -> c_int;
    fn poll(fds: *mut PollFd, count: PollCount, timeout_ms: c_int) -> c_int;
}

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn getsockopt(
        fd: c_int,
        level: c_int,
        name: c_int,
        value: *mut c_void,
        len: *mut c_uint,
    ) -> c_int;
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn setsockopt(fd: c_int, level: c_int, name: c_int, value: *const c_int, len: c_uint) -> c_int;
    fn getpeereid(fd: c_int, uid: *mut c_uint, gid: *mut c_uint) -> c_int;
    fn acl_get_fd_np(fd: c_int, kind: c_int) -> *mut c_void;
    fn acl_free(acl: *mut c_void) -> c_int;
}

pub(super) fn fill_random(output: &mut [u8]) -> io::Result<()> {
    File::open("/dev/urandom")?.read_exact(output)
}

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
            .custom_flags(O_DIRECTORY | O_NOFOLLOW)
            .open(&path)?;
        verify_private(&file, true)?;
        Ok(Self { path, file })
    }

    pub(super) fn open_file(&self, name: &str) -> io::Result<File> {
        let file = self.open_relative(&CString::new(name)?, 0)?;
        verify_private(&file, false)?;
        Ok(file)
    }

    pub(super) fn create_file(&self, name: &str) -> io::Result<File> {
        let name = CString::new(name)?;
        let file = self.open_relative(&name, O_RDWR | O_CREAT | O_EXCL)?;
        if let Err(error) = verify_private(&file, false) {
            let _ = remove_relative(&self.file, &name);
            return Err(error);
        }
        Ok(file)
    }

    fn open_relative(&self, name: &CStr, mode: c_int) -> io::Result<File> {
        // SAFETY: `name` is NUL-terminated, the directory fd is live and the mode is supplied.
        let raw = unsafe {
            openat(
                self.file.as_raw_fd(),
                name.as_ptr(),
                mode | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK,
                0o600u32,
            )
        };
        owned_fd(raw).map(File::from)
    }

    pub(super) fn replace(&self, from: &str, to: &str) -> io::Result<()> {
        let from = CString::new(from)?;
        let to = CString::new(to)?;
        let directory = self.file.as_raw_fd();
        // SAFETY: The names are NUL-terminated and relative to the same live directory.
        status(unsafe { renameat(directory, from.as_ptr(), directory, to.as_ptr()) })
    }

    pub(super) fn remove(&self, name: &str) -> io::Result<()> {
        remove_relative(&self.file, &CString::new(name)?)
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
    status(unsafe { unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) })
}

fn verify_private(file: &File, directory: bool) -> io::Result<()> {
    let metadata = file.metadata()?;
    let mode = if directory { 0o700 } else { 0o600 };
    let kind_matches = if directory {
        metadata.is_dir()
    } else {
        metadata.is_file()
    };
    // SAFETY: geteuid has no inputs or memory requirements.
    if !kind_matches || metadata.uid() != unsafe { geteuid() } || metadata.mode() & 0o7777 != mode {
        return Err(not_private());
    }
    #[cfg(target_os = "macos")]
    verify_no_extended_acl(file)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn verify_no_extended_acl(file: &File) -> io::Result<()> {
    const ACL_TYPE_EXTENDED: c_int = 0x100;
    const ENOENT: c_int = 2;
    const ENOATTR: c_int = 93;
    // SAFETY: The live file descriptor identifies the same object checked for POSIX permissions.
    let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        let error = io::Error::last_os_error();
        return if matches!(error.raw_os_error(), Some(ENOENT | ENOATTR)) {
            Ok(())
        } else {
            Err(error)
        };
    }
    // SAFETY: A non-null `acl` was allocated by acl_get_fd_np and is owned here.
    unsafe { acl_free(acl) };
    Err(not_private())
}

fn not_private() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "control path requires current-user ownership and private permissions",
    )
}

pub(super) fn socket_path_fits(path: &Path) -> bool {
    path.as_os_str().as_bytes().len() < SOCKET_PATH_BYTES
}

pub(super) fn connect_socket(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= SOCKET_PATH_BYTES || bytes.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let length = (std::mem::offset_of!(UnixAddress, path) + bytes.len() + 1) as c_uint;
    let mut address = UnixAddress {
        #[cfg(target_os = "macos")]
        length: length as u8,
        family: AF_UNIX as _,
        path: [0; SOCKET_PATH_BYTES],
    };
    address.path[..bytes.len()].copy_from_slice(bytes);

    #[cfg(target_os = "linux")]
    let kind = SOCK_STREAM | O_CLOEXEC;
    #[cfg(target_os = "macos")]
    let kind = SOCK_STREAM;
    // SAFETY: These socket arguments have no pointer lifetimes and transfer ownership on success.
    let fd = owned_fd(unsafe { socket(c_int::from(AF_UNIX), kind, 0) })?;
    #[cfg(target_os = "macos")]
    {
        const F_SETFD: c_int = 2;
        const FD_CLOEXEC: c_int = 1;
        const SOL_SOCKET: c_int = 0xffff;
        const SO_NOSIGPIPE: c_int = 0x1022;
        // SAFETY: This command takes an integer flag for the live descriptor.
        status(unsafe { fcntl(fd.as_raw_fd(), F_SETFD, FD_CLOEXEC) })?;
        // SAFETY: setsockopt reads a single initialized integer from the supplied pointer.
        status(unsafe {
            setsockopt(
                fd.as_raw_fd(),
                SOL_SOCKET,
                SO_NOSIGPIPE,
                &1,
                size_of::<c_int>() as c_uint,
            )
        })?;
    }
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(true)?;
    // SAFETY: The address is initialized through the supplied length, including its terminator.
    let result = unsafe { connect(stream.as_raw_fd(), &address, length) };
    if result != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(EINPROGRESS) && error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
        wait_for_connect(&stream, deadline)?;
    }
    verify_peer(&stream)?;
    stream.set_nonblocking(false)?;
    Ok(stream)
}

fn wait_for_connect(stream: &UnixStream, deadline: Instant) -> io::Result<()> {
    let mut descriptor = PollFd {
        fd: stream.as_raw_fd(),
        events: POLLOUT,
        revents: 0,
    };
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let millis = wait.as_millis().clamp(1, c_int::MAX as u128) as c_int;
        // SAFETY: The single `pollfd` is initialized and writable throughout the call.
        let ready = unsafe { poll(&mut descriptor, 1, millis) };
        if ready > 0 {
            return stream.take_error()?.map_or(Ok(()), Err);
        }
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

pub(super) fn verify_peer(stream: &UnixStream) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    let uid = {
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: The connected descriptor is live and both output integers are writable.
        status(unsafe { getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) })?;
        uid
    };
    #[cfg(target_os = "linux")]
    let uid = {
        #[cfg(any(
            target_arch = "mips",
            target_arch = "mips64",
            target_arch = "mips32r6",
            target_arch = "mips64r6"
        ))]
        const PEER_CREDENTIAL_OPTION: (c_int, c_int) = (0xffff, 18);
        #[cfg(any(target_arch = "powerpc", target_arch = "powerpc64"))]
        const PEER_CREDENTIAL_OPTION: (c_int, c_int) = (1, 21);
        #[cfg(any(target_arch = "sparc", target_arch = "sparc64"))]
        const PEER_CREDENTIAL_OPTION: (c_int, c_int) = (0xffff, 0x40);
        #[cfg(not(any(
            target_arch = "mips",
            target_arch = "mips64",
            target_arch = "mips32r6",
            target_arch = "mips64r6",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "sparc",
            target_arch = "sparc64"
        )))]
        const PEER_CREDENTIAL_OPTION: (c_int, c_int) = (1, 17);
        let (level, option) = PEER_CREDENTIAL_OPTION;

        #[repr(C)]
        struct Credentials {
            pid: c_int,
            uid: c_uint,
            gid: c_uint,
        }
        let mut credentials = Credentials {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut length = size_of::<Credentials>() as c_uint;
        // SAFETY: SO_PEERCRED writes at most `length` bytes into a writable ucred struct.
        status(unsafe {
            getsockopt(
                stream.as_raw_fd(),
                level,
                option,
                (&raw mut credentials).cast(),
                &mut length,
            )
        })?;
        if length as usize != size_of::<Credentials>() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        credentials.uid
    };
    // SAFETY: geteuid has no inputs or memory requirements.
    if uid != unsafe { geteuid() } {
        return Err(not_private());
    }
    Ok(())
}

fn owned_fd(fd: RawFd) -> io::Result<OwnedFd> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The caller is transferring a fresh descriptor from a successful open or socket call.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn status(result: c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
