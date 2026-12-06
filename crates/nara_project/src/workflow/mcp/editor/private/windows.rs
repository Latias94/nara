use std::{
    ffi::c_void,
    fs::{File, OpenOptions},
    io,
    mem::size_of,
    os::windows::{
        fs::{MetadataExt as _, OpenOptionsExt as _},
        io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
    },
    path::{Component, Path, Prefix},
    ptr,
};

use windows_sys::Win32::{
    Foundation::{ERROR_INSUFFICIENT_BUFFER, HANDLE, LocalFree},
    Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation,
        GetSecurityDescriptorControl, GetTokenInformation, OWNER_SECURITY_INFORMATION, PSID,
        SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::{
        FILE_ALL_ACCESS, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        GetDriveTypeW, READ_CONTROL,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const DRIVE_FIXED: u32 = 3;
const DRIVE_RAMDISK: u32 = 6;
const OWNER_AND_DACL: u32 = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
const SE_FILE_OBJECT: u32 = 1;

// File-handle security information lives in a Win32 submodule outside the enabled features.
#[link(name = "advapi32")]
unsafe extern "system" {
    fn GetSecurityInfo(
        handle: HANDLE,
        object_type: u32,
        security_info: u32,
        owner: *mut PSID,
        group: *mut PSID,
        dacl: *mut *mut ACL,
        sacl: *mut *mut ACL,
        descriptor: *mut *mut c_void,
    ) -> u32;
}

struct SecurityDescriptor(*mut c_void);

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: This owns the descriptor allocated by GetSecurityInfo.
        unsafe { LocalFree(self.0) };
    }
}

pub(super) fn open(root: &Path, filename: &str) -> io::Result<File> {
    let Some(Component::Prefix(prefix)) = root.components().next() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let volume = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: volume is a terminated drive root string.
    if !matches!(
        unsafe { GetDriveTypeW(volume.as_ptr()) },
        DRIVE_FIXED | DRIVE_RAMDISK
    ) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    // Leave the directory handle open without delete sharing while opening the record.
    let dir = OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(root)?;
    let metadata = dir.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let user = current_user()?;
    // SAFETY: GetTokenInformation populated a TOKEN_USER and its SID into the aligned buffer.
    let sid = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    check_privacy(&dir, sid)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(root.join(filename))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    check_privacy(&file, sid)?;
    Ok(file)
}

fn current_user() -> io::Result<Vec<usize>> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: token points to storage for the handle returned on success.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The successful call returned a new handle owned by this function.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    read_security_buffer(|buffer, capacity, needed| {
        // SAFETY: The token and caller-provided buffer remain valid through the call.
        unsafe { GetTokenInformation(token.as_raw_handle(), TokenUser, buffer, capacity, needed) }
    })
}

fn check_privacy(file: &File, user: PSID) -> io::Result<()> {
    let mut owner = ptr::null_mut();
    let mut dacl = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    // SAFETY: The file grants READ_CONTROL and the outputs receive data owned by the descriptor.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_AND_DACL,
            &mut owner,
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let descriptor = SecurityDescriptor(descriptor);
    let mut control = 0;
    let mut revision = 0;
    // SAFETY: Non-null pointers refer to live OS-issued security information.
    unsafe {
        if owner.is_null()
            || EqualSid(owner, user) == 0
            || dacl.is_null()
            || descriptor.0.is_null()
            || GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) == 0
            || control & SE_DACL_PROTECTED == 0
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }

    let mut info = ACL_SIZE_INFORMATION::default();
    // SAFETY: dacl refers to validated OS data and info receives ACL_SIZE_INFORMATION.
    if unsafe {
        GetAclInformation(
            dacl,
            ptr::from_mut(&mut info).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut ace = ptr::null_mut();
    // SAFETY: The ACL is live. If present, the ACE header and SID are validated OS data.
    unsafe {
        if info.AceCount != 1 || GetAce(dacl, 0, &mut ace) == 0 || ace.is_null() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let header = &*ace.cast::<ACE_HEADER>();
        if header.AceType != ACCESS_ALLOWED_ACE_TYPE
            || header.AceFlags != 0
            || usize::from(header.AceSize) < size_of::<ACCESS_ALLOWED_ACE>()
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
        if (*ace).Mask != FILE_ALL_ACCESS
            || EqualSid(ptr::addr_of_mut!((*ace).SidStart).cast(), user) == 0
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}

fn read_security_buffer(
    mut read: impl FnMut(*mut std::ffi::c_void, u32, &mut u32) -> i32,
) -> io::Result<Vec<usize>> {
    let mut needed = 0;
    if read(ptr::null_mut(), 0, &mut needed) != 0
        || io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
        || needed == 0
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    // Pointer alignment accommodates both a TOKEN_USER and a security descriptor.
    let mut buffer = vec![0_usize; (needed as usize).div_ceil(size_of::<usize>())];
    if read(buffer.as_mut_ptr().cast(), needed, &mut needed) == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buffer)
}
