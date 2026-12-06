use std::{
    ffi::c_void,
    fs::{self, File},
    io,
    os::windows::{
        ffi::OsStrExt as _,
        fs::MetadataExt as _,
        io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const READ_CONTROL: u32 = 0x0002_0000;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_ALL_ACCESS: u32 = 0x001f_01ff;
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;
const FILE_SHARE_DELETE: u32 = 4;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const CREATE_NEW: u32 = 1;
const OPEN_EXISTING: u32 = 3;
const TOKEN_QUERY: u32 = 8;
const TOKEN_USER: u32 = 1;
const SE_FILE_OBJECT: u32 = 1;
const OWNER_SECURITY_INFORMATION: u32 = 1;
const DACL_SECURITY_INFORMATION: u32 = 4;
const SE_DACL_PROTECTED: u16 = 0x1000;
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const SDDL_REVISION_1: u32 = 1;
const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 2;

#[repr(C)]
struct SecurityAttributes {
    len: u32,
    descriptor: *mut c_void,
    inherit_handle: i32,
}

#[repr(C)]
struct Acl {
    revision: u8,
    reserved: u8,
    bytes: u16,
    ace_count: u16,
    reserved2: u16,
}

#[repr(C)]
struct AccessAllowedAce {
    kind: u8,
    flags: u8,
    bytes: u16,
    mask: u32,
    sid_start: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
    fn CreateDirectoryW(path: *const u16, attributes: *const SecurityAttributes) -> i32;
    fn CreateFileW(
        path: *const u16,
        access: u32,
        share: u32,
        attributes: *const SecurityAttributes,
        disposition: u32,
        flags: u32,
        template: *mut c_void,
    ) -> *mut c_void;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
    fn GetTokenInformation(
        token: *mut c_void,
        class: u32,
        information: *mut c_void,
        capacity: u32,
        length: *mut u32,
    ) -> i32;
    fn ConvertSidToStringSidW(sid: *const c_void, string_sid: *mut *mut u16) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        text: *const u16,
        revision: u32,
        descriptor: *mut *mut c_void,
        length: *mut u32,
    ) -> i32;
    fn GetSecurityInfo(
        handle: *mut c_void,
        object_type: u32,
        information: u32,
        owner: *mut *mut c_void,
        group: *mut *mut c_void,
        dacl: *mut *mut Acl,
        sacl: *mut *mut Acl,
        descriptor: *mut *mut c_void,
    ) -> u32;
    fn GetSecurityDescriptorControl(
        descriptor: *mut c_void,
        control: *mut u16,
        revision: *mut u32,
    ) -> i32;
    fn GetAce(acl: *const Acl, index: u32, ace: *mut *mut c_void) -> i32;
}

#[link(name = "bcrypt")]
unsafe extern "system" {
    fn BCryptGenRandom(algorithm: *mut c_void, output: *mut u8, length: u32, flags: u32) -> i32;
}

pub(super) fn fill_random(output: &mut [u8]) -> io::Result<()> {
    let length = u32::try_from(output.len()).map_err(io::Error::other)?;
    // SAFETY: The writable output has `length` bytes. This flag requires a null algorithm.
    let status = unsafe {
        BCryptGenRandom(
            null_mut(),
            output.as_mut_ptr(),
            length,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        return Err(io::Error::other(format!(
            "BCryptGenRandom failed ({status:#x})"
        )));
    }
    Ok(())
}

pub(super) struct PrivateDirectory {
    path: PathBuf,
    owner_sid: String,
    // Keep the checked directory open without delete sharing for the publication lifetime.
    _handle: File,
}

impl PrivateDirectory {
    pub(super) fn open(path: PathBuf, create: bool) -> io::Result<Self> {
        let owner_sid = current_user_sid()?;
        let wide = wide_path(&path)?;
        if create {
            let security = owner_security(&owner_sid)?;
            // SAFETY: The path is terminated and both the attributes and descriptor stay live.
            if unsafe { CreateDirectoryW(wide.as_ptr(), &security.attributes()) } == 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
            }
        }
        let handle = open_handle(
            &wide,
            READ_CONTROL | FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
        )?;
        verify_private(&handle, &owner_sid, true)?;
        Ok(Self {
            path,
            owner_sid,
            _handle: handle,
        })
    }

    pub(super) fn open_file(&self, name: &str) -> io::Result<File> {
        let wide = wide_path(&self.path.join(name))?;
        let file = open_handle(
            &wide,
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            0,
        )?;
        verify_private(&file, &self.owner_sid, false)?;
        Ok(file)
    }

    pub(super) fn create_file(&self, name: &str) -> io::Result<File> {
        let wide = wide_path(&self.path.join(name))?;
        let security = owner_security(&self.owner_sid)?;
        let file = open_handle(
            &wide,
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            &security.attributes(),
            CREATE_NEW,
            0,
        )?;
        if let Err(error) = verify_private(&file, &self.owner_sid, false) {
            drop(file);
            let _ = self.remove(name);
            return Err(error);
        }
        Ok(file)
    }

    pub(super) fn replace(&self, from: &str, to: &str) -> io::Result<()> {
        fs::rename(self.path.join(from), self.path.join(to))
    }

    pub(super) fn remove(&self, name: &str) -> io::Result<()> {
        fs::remove_file(self.path.join(name))
    }
}

fn open_handle(
    path: &[u16],
    access: u32,
    share: u32,
    attributes: *const SecurityAttributes,
    disposition: u32,
    flags: u32,
) -> io::Result<File> {
    // SAFETY: Callers provide a terminated path and null or live security attributes.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            access,
            share,
            attributes,
            disposition,
            flags | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        )
    };
    if handle as isize == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: On success CreateFileW returns a new owned handle.
    Ok(File::from(unsafe { OwnedHandle::from_raw_handle(handle) }))
}

fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "control path contains a NUL",
        ));
    }
    wide.push(0);
    Ok(wide)
}

struct LocalAllocation(*mut c_void);

impl LocalAllocation {
    fn attributes(&self) -> SecurityAttributes {
        SecurityAttributes {
            len: size_of::<SecurityAttributes>() as u32,
            descriptor: self.0,
            inherit_handle: 0,
        }
    }
}

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SAFETY: This wrapper owns allocations returned by Win32 that require LocalFree.
        unsafe { LocalFree(self.0) };
    }
}

fn current_user_sid() -> io::Result<String> {
    let mut token = null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo-handle and `token` receives a fresh handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken succeeded and transferred ownership of the token handle.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    // TOKEN_USER starts with a SID pointer, followed by attributes and up to 68 bytes of SID.
    let mut storage = [0usize; 32];
    let mut length = 0;
    // SAFETY: The buffer is aligned and writable for the documented maximum TOKEN_USER size.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TOKEN_USER,
            storage.as_mut_ptr().cast(),
            size_of_val(&storage) as u32,
            &mut length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The first field is an initialized SID pointer into `storage` after a successful call.
    sid_string(unsafe { *storage.as_ptr().cast::<*const c_void>() })
}

fn sid_string(sid: *const c_void) -> io::Result<String> {
    let mut text = null_mut();
    // SAFETY: The caller obtained the SID from a live security descriptor or token buffer.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let text = LocalAllocation(text.cast());
    let start = text.0.cast::<u16>();
    let mut length = 0;
    // SAFETY: A successful call returns a live NUL-terminated UTF-16 string until LocalFree.
    let units = unsafe {
        while *start.add(length) != 0 {
            length += 1;
        }
        std::slice::from_raw_parts(start, length)
    };
    String::from_utf16(units).map_err(io::Error::other)
}

fn owner_security(sid: &str) -> io::Result<LocalAllocation> {
    // Explicit owner and protected DACL with one full-access ACE for that account.
    security_descriptor(&format!("O:{sid}D:P(A;;FA;;;{sid})"))
}

fn security_descriptor(sddl: &str) -> io::Result<LocalAllocation> {
    let sddl: Vec<_> = sddl.encode_utf16().chain([0]).collect();
    let mut descriptor = null_mut();
    // SAFETY: The input is NUL-terminated; the out pointer receives a LocalFree allocation.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(LocalAllocation(descriptor))
}

fn verify_private(file: &File, expected_sid: &str, is_directory: bool) -> io::Result<()> {
    let attrs = file.metadata()?.file_attributes();
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (attrs & FILE_ATTRIBUTE_DIRECTORY != 0) != is_directory
    {
        return Err(not_private());
    }

    let (mut owner, mut acl, mut descriptor) = (null_mut(), null_mut(), null_mut());
    // SAFETY: This live filesystem handle grants READ_CONTROL. Output pointers stay valid until
    // the returned descriptor is freed.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let descriptor = LocalAllocation(descriptor);
    if owner.is_null() || acl.is_null() || sid_string(owner)? != expected_sid {
        return Err(not_private());
    }
    let (mut control, mut revision) = (0, 0);
    // SAFETY: The descriptor is live and the output pointers are writable.
    if unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `acl` is a non-null DACL in the owned descriptor.
    if control & SE_DACL_PROTECTED == 0 || unsafe { (*acl).ace_count } != 1 {
        return Err(not_private());
    }
    let mut ace = null_mut();
    // SAFETY: The DACL contains exactly one ACE and `ace` is a writable out pointer.
    if unsafe { GetAce(acl, 0, &mut ace) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let ace = ace.cast::<AccessAllowedAce>();
    // SAFETY: The OS-provided ACE starts with the common ACE_HEADER. Only a full-length allow ACE
    // is interpreted as an AccessAllowedAce and its SID remains part of the live descriptor.
    let sid = unsafe {
        if (*ace).kind != ACCESS_ALLOWED_ACE_TYPE
            || (*ace).flags != 0
            || usize::from((*ace).bytes) < size_of::<AccessAllowedAce>()
            || (*ace).mask != FILE_ALL_ACCESS
        {
            return Err(not_private());
        }
        (&raw const (*ace).sid_start).cast()
    };
    if sid_string(sid)? != expected_sid {
        return Err(not_private());
    }
    Ok(())
}

fn not_private() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "control path requires a protected owner-only DACL",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_a_dacl_with_an_additional_reader() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let owner = current_user_sid().unwrap();
        let security =
            security_descriptor(&format!("O:{owner}D:P(A;;FA;;;{owner})(A;;FR;;;WD)")).unwrap();

        let public_dir = root.join("public");
        let wide = wide_path(&public_dir).unwrap();
        // SAFETY: The path and owner security descriptor stay live throughout the call.
        assert_ne!(
            unsafe { CreateDirectoryW(wide.as_ptr(), &security.attributes()) },
            0
        );
        let result = PrivateDirectory::open(public_dir, false).map(drop);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);

        let private_path = root.join("private");
        let directory = PrivateDirectory::open(private_path.clone(), true).unwrap();
        let path = wide_path(&private_path.join("record.json")).unwrap();
        let file = open_handle(
            &path,
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            &security.attributes(),
            CREATE_NEW,
            0,
        )
        .unwrap();
        drop(file);
        assert_eq!(
            directory.open_file("record.json").unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
