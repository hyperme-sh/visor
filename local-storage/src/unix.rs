use super::{refused, Open};
use std::{
    ffi::CString,
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
};
fn owned(meta: &fs::Metadata, private: bool) -> bool {
    meta.uid() == unsafe { libc::geteuid() } && (!private || meta.mode() & 0o077 == 0)
}
fn open_dir(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path.components().collect::<PathBuf>())
}

pub fn open(path: &Path, mode: Open) -> io::Result<File> {
    let name = path.file_name().ok_or_else(refused)?;
    let parent = path.parent().ok_or_else(refused)?;
    // Path::file_name normalizes trailing separators and dot components.
    let last = path
        .as_os_str()
        .as_bytes()
        .rsplit(|byte| *byte == b'/')
        .next();
    if last != Some(name.as_bytes()) {
        return Err(refused());
    }
    let name = CString::new(name.as_bytes()).map_err(|_| refused())?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let directory = open_dir(parent)?;
    let (access, private) = match mode {
        Open::Read { private } => (libc::O_RDONLY, private),
        Open::Lock => (libc::O_RDWR | libc::O_CREAT, true),
        Open::New => (libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, true),
    };
    if private {
        let meta = directory.metadata()?;
        let uid = unsafe { libc::geteuid() };
        // Sticky directories such as /tmp protect an owner's entry from other writers.
        let replaceable_by_other_users =
            meta.mode() & 0o022 != 0 && meta.mode() & libc::S_ISVTX as u32 == 0;
        if (meta.uid() != uid && meta.uid() != 0) || replaceable_by_other_users {
            return Err(refused());
        }
    }

    // Resolve the leaf under the checked directory, even if its path changes.
    let flags = access | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            flags,
            0o600 as libc::c_int,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || !owned(&meta, private) {
        return Err(refused());
    }
    Ok(file)
}
pub fn check_dir(path: &Path) -> io::Result<()> {
    if owned(&open_dir(path)?.metadata()?, true) {
        Ok(())
    } else {
        Err(refused())
    }
}
pub fn create_dir(path: &Path) -> io::Result<bool> {
    let created = match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(e),
    };
    check_dir(path)?;
    Ok(created)
}
pub fn lock(file: &File) -> io::Result<()> {
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
pub fn unlock(file: &File) {
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
}
pub fn replace(source: &Path, target: &Path) -> io::Result<()> {
    fs::rename(source, target)
}
pub fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}
