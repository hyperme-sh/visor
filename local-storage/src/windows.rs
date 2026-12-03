use super::{refused, Open};
use std::{
    ffi::c_void,
    fs::File,
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle},
    },
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, *},
    Storage::FileSystem::*,
    System::{SystemServices::ACCESS_ALLOWED_ACE_TYPE, Threading::*, IO::OVERLAPPED},
};

struct Allocation(*mut c_void);
impl Drop for Allocation {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}
struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
fn wide(path: &Path) -> io::Result<Vec<u16>> {
    let mut value: Vec<u16> = path.as_os_str().encode_wide().collect();
    if value.contains(&0) {
        return Err(refused());
    }
    value.push(0);
    Ok(value)
}
unsafe fn sid_text(sid: PSID) -> io::Result<String> {
    if sid.is_null() || IsValidSid(sid) == 0 {
        return Err(refused());
    }
    let mut text = null_mut();
    if ConvertSidToStringSidW(sid, &mut text) == 0 {
        return Err(io::Error::last_os_error());
    }
    let _allocation = Allocation(text.cast());
    let mut count = 0;
    while *text.add(count) != 0 {
        count += 1;
    }
    String::from_utf16(std::slice::from_raw_parts(text, count)).map_err(|_| refused())
}
fn current_user() -> io::Result<String> {
    process_user(unsafe { GetCurrentProcess() })
}
fn process_user(process: HANDLE) -> io::Result<String> {
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = Handle(token);
        let mut size = 0;
        GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut size);
        if size == 0 || size > 65536 {
            return Err(refused());
        }
        // TOKEN_USER contains pointers; use aligned storage for the variable-size result.
        let mut bytes = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
        if GetTokenInformation(
            token.0,
            TokenUser,
            bytes.as_mut_ptr().cast(),
            size,
            &mut size,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        sid_text((*(bytes.as_ptr().cast::<TOKEN_USER>())).User.Sid)
    }
}
fn descriptor() -> io::Result<Allocation> {
    let user = current_user()?;
    let sddl: Vec<u16> = format!("O:{user}D:P(A;;FA;;;{user})(A;;FA;;;SY)")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut descriptor = null_mut();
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
    Ok(Allocation(descriptor))
}
fn validate(file: &File, directory: bool, private: bool) -> io::Result<()> {
    unsafe {
        let handle = file.as_raw_handle();
        if GetFileType(handle) != FILE_TYPE_DISK {
            return Err(refused());
        }
        let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        if GetFileInformationByHandle(handle, &mut info) == 0 {
            return Err(io::Error::last_os_error());
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory
            || (!directory && info.nNumberOfLinks != 1)
        {
            return Err(refused());
        }
        check_security(handle, SE_FILE_OBJECT, private)
    }
}
fn check_security(handle: HANDLE, kind: SE_OBJECT_TYPE, private: bool) -> io::Result<()> {
    unsafe {
        let mut owner = null_mut();
        let mut acl = null_mut();
        let mut descriptor = null_mut();
        let result = GetSecurityInfo(
            handle,
            kind,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        );
        if result != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(result as i32));
        }
        let _allocation = Allocation(descriptor);
        let user = current_user()?;
        if sid_text(owner)? != user {
            return Err(refused());
        }
        if private {
            check_private_acl(descriptor, acl, &user)?;
        }
        Ok(())
    }
}
// GetSecurityInfo returns the ACL inside the allocation owned by the descriptor.
unsafe fn check_private_acl(
    descriptor: PSECURITY_DESCRIPTOR,
    acl: *mut ACL,
    user: &str,
) -> io::Result<()> {
    if descriptor.is_null() || acl.is_null() || !acl.cast::<u32>().is_aligned() {
        return Err(refused());
    }
    let offset = (acl as usize)
        .checked_sub(descriptor as usize)
        .ok_or_else(refused)?;
    let available = (GetSecurityDescriptorLength(descriptor) as usize)
        .checked_sub(offset)
        .ok_or_else(refused)?;
    if available < std::mem::size_of::<ACL>() {
        return Err(refused());
    }
    let acl_size = std::ptr::addr_of!((*acl).AclSize).read() as usize;
    if !(std::mem::size_of::<ACL>()..=available).contains(&acl_size) || IsValidAcl(acl) == 0 {
        return Err(refused());
    }
    let mut info = ACL_SIZE_INFORMATION::default();
    if GetAclInformation(
        acl,
        (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
        std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
        AclSizeInformation,
    ) == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut offset = std::mem::size_of::<ACL>();
    let used = info.AclBytesInUse as usize;
    if !(offset..=acl_size).contains(&used) {
        return Err(refused());
    }

    // Validate each range before reading the header, then again before passing the SID to Win32.
    let acl_bytes = acl.cast::<u8>();
    for _ in 0..info.AceCount {
        let remaining = used - offset;
        if remaining < std::mem::size_of::<ACE_HEADER>() {
            return Err(refused());
        }
        let ace = acl_bytes.add(offset);
        let header = ace.cast::<ACE_HEADER>().read_unaligned();
        let ace_size = header.AceSize as usize;
        let sid_start = std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart);
        if header.AceType != ACCESS_ALLOWED_ACE_TYPE as u8
            || ace_size > remaining
            || ace_size % std::mem::align_of::<u32>() != 0
            || ace_size < sid_start + std::mem::offset_of!(SID, SubAuthority)
        {
            return Err(refused());
        }
        let sid = ace.add(sid_start);
        let subauthorities = sid.add(std::mem::offset_of!(SID, SubAuthorityCount)).read();
        if GetSidLengthRequired(subauthorities) as usize > ace_size - sid_start {
            return Err(refused());
        }
        let trustee = sid_text(sid.cast())?;
        if trustee != user && trustee != "S-1-5-18" && trustee != "S-1-5-32-544" {
            return Err(refused());
        }
        offset += ace_size;
    }
    if offset != used {
        return Err(refused());
    }
    Ok(())
}
pub fn open(path: &Path, mode: Open) -> io::Result<File> {
    let path = wide(path)?;
    let descriptor = descriptor()?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let (access, creation, private) = match mode {
        Open::Read { private } => (GENERIC_READ | READ_CONTROL, OPEN_EXISTING, private),
        Open::Lock => (
            GENERIC_READ | GENERIC_WRITE | READ_CONTROL,
            OPEN_ALWAYS,
            true,
        ),
        Open::New => (
            GENERIC_READ | GENERIC_WRITE | READ_CONTROL,
            CREATE_NEW,
            true,
        ),
    };
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            &attributes,
            creation,
            FILE_ATTRIBUTE_NORMAL
                | FILE_FLAG_OPEN_REPARSE_POINT
                | SECURITY_SQOS_PRESENT
                | SECURITY_IDENTIFICATION,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let file = unsafe { File::from_raw_handle(handle) };
    validate(&file, false, private)?;
    Ok(file)
}
pub fn check_dir(path: &Path) -> io::Result<()> {
    let path = wide(path)?;
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            READ_CONTROL,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS
                | FILE_FLAG_OPEN_REPARSE_POINT
                | SECURITY_SQOS_PRESENT
                | SECURITY_IDENTIFICATION,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let file = unsafe { File::from_raw_handle(handle) };
    validate(&file, true, true)
}
pub fn create_dir(path: &Path) -> io::Result<bool> {
    let name = wide(path)?;
    let descriptor = descriptor()?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let created = if unsafe { CreateDirectoryW(name.as_ptr(), &attributes) } != 0 {
        true
    } else {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) {
            false
        } else {
            return Err(error);
        }
    };
    check_dir(path)?;
    Ok(created)
}
pub fn lock(file: &File) -> io::Result<()> {
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    if unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    } == 0
    {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
pub fn unlock(file: &File) {
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    unsafe {
        UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut overlapped);
    }
}
pub fn replace(source: &Path, target: &Path) -> io::Result<()> {
    if unsafe {
        MoveFileExW(
            wide(source)?.as_ptr(),
            wide(target)?.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
// File contents are flushed before MoveFileExW's write-through replacement.
pub fn sync_dir(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn broad_acl_and_directory_junction_are_refused() {
        let directory = crate::tests::Temp::new();
        let path = directory.0.join("data");
        let user = current_user().unwrap();
        let sddl: Vec<u16> = format!("O:{user}D:P(A;;FA;;;{user})(A;;FR;;;WD)")
            .encode_utf16()
            .chain([0])
            .collect();
        let file = unsafe {
            let mut sd = null_mut();
            assert_ne!(
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    null_mut()
                ),
                0
            );
            let _allocation = Allocation(sd);
            let attributes = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            // Create an explicitly unsafe source, without mutating permissions
            // on a handle opened with production data-only access rights.
            let handle = CreateFileW(
                wide(&path).unwrap().as_ptr(),
                GENERIC_READ | GENERIC_WRITE | READ_CONTROL,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                &attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL
                    | FILE_FLAG_OPEN_REPARSE_POINT
                    | SECURITY_SQOS_PRESENT
                    | SECURITY_IDENTIFICATION,
                null_mut(),
            );
            assert_ne!(handle, INVALID_HANDLE_VALUE);
            File::from_raw_handle(handle)
        };
        assert!(validate(&file, false, true).is_err());
        assert!(open(&path, Open::Read { private: true }).is_err());
        assert!(open(&path, Open::Read { private: false }).is_ok());
        let junction = directory.0.join("junction");
        let result = std::process::Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&directory.0)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "junction fixture could not be created"
        );
        assert!(check_dir(&junction).is_err());
        std::fs::remove_dir(junction).unwrap();
    }
}

/// Public SID used only to scope a local pipe name, never as authentication.
pub fn user_sid() -> io::Result<String> {
    current_user()
}

/// The pointer is valid only for the duration of the callback.
pub fn private_attributes<T>(create: impl FnOnce(*mut c_void) -> io::Result<T>) -> io::Result<T> {
    let descriptor = descriptor()?;
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    create(std::ptr::addr_of_mut!(attributes).cast())
}

/// Verify an opened local kernel object before exchanging application data.
pub fn check_private_object(object: &impl AsRawHandle) -> io::Result<()> {
    check_security(object.as_raw_handle(), SE_KERNEL_OBJECT, true)
}

/// Read the OS token owner of an existing process; no caller-supplied identity.
pub fn process_user_sid(pid: u32) -> io::Result<String> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(io::Error::last_os_error());
    }
    let process = Handle(process);
    process_user(process.0)
}

#[cfg(test)]
#[test]
fn process_owner_matches_current_os_token() {
    assert_eq!(
        process_user_sid(std::process::id()).unwrap(),
        user_sid().unwrap()
    );
    assert!(process_user_sid(0).is_err());
}
