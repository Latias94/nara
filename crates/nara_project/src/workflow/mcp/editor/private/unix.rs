use std::{
    ffi::CString,
    fs::{File, Metadata, OpenOptions},
    io,
    os::{
        fd::{AsRawFd as _, FromRawFd as _},
        unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    },
    path::Path,
};

pub(super) fn open(root: &Path, filename: &str) -> io::Result<File> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_NONBLOCK)
        .open(root)?;
    // SAFETY: geteuid has no preconditions.
    let user = unsafe { libc::geteuid() };
    let metadata = dir.metadata()?;
    if !metadata.is_dir() || !private(&metadata, user, 0o700) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(target_os = "macos")]
    check_acl(&dir)?;
    let filename = CString::new(filename).map_err(io::Error::other)?;
    // SAFETY: The open directory and filename live through the call. No mode argument is needed.
    let descriptor = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            filename.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if descriptor < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a fresh, valid descriptor owned by this function.
    let file = unsafe { File::from_raw_fd(descriptor) };
    let metadata = file.metadata()?;
    if !metadata.is_file() || !private(&metadata, user, 0o600) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(target_os = "macos")]
    check_acl(&file)?;
    Ok(file)
}

fn private(metadata: &Metadata, user: libc::uid_t, mode: u32) -> bool {
    metadata.uid() == user && metadata.mode() & 0o7777 == mode
}

#[cfg(target_os = "macos")]
fn check_acl(file: &File) -> io::Result<()> {
    use std::ffi::{c_int, c_void};

    const ACL_TYPE_EXTENDED: c_int = 0x100;
    unsafe extern "C" {
        fn acl_get_fd_np(fd: c_int, acl_type: c_int) -> *mut c_void;
        fn acl_free(acl: *mut c_void) -> c_int;
    }

    // SAFETY: The descriptor is open and the ACL selector is valid on macOS.
    let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        let error = io::Error::last_os_error();
        return if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENOATTR)) {
            Ok(())
        } else {
            Err(error)
        };
    }
    // SAFETY: acl_get_fd_np returned an owned ACL allocation.
    unsafe { acl_free(acl) };
    Err(io::ErrorKind::PermissionDenied.into())
}
