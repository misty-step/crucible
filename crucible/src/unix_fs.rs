use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;

pub(crate) fn c_string(value: &OsStr) -> io::Result<CString> {
    CString::new(value.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))
}

pub(crate) fn metadata_at_no_follow(parent: &File, name: &OsStr) -> io::Result<libc::stat> {
    let name = c_string(name)?;
    let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `parent` owns a valid descriptor, `name` is a live NUL-terminated pointer,
    // and `metadata` is valid writable storage that `fstatat` initializes only on success.
    if unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            name.as_ptr(),
            metadata.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
    {
        // SAFETY: The successful `fstatat` call initialized every byte of `metadata`.
        Ok(unsafe { metadata.assume_init() })
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(crate) fn open_directory_at(parent: &File, name: &OsStr) -> io::Result<File> {
    open_entry_at(parent, name, true)
}

pub(crate) fn open_file_at(parent: &File, name: &OsStr) -> io::Result<File> {
    open_entry_at(parent, name, false)
}

pub(crate) fn open_entry_at(parent: &File, name: &OsStr, directory: bool) -> io::Result<File> {
    open_at(
        parent,
        name,
        libc::O_RDONLY
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | if directory {
                libc::O_DIRECTORY
            } else {
                libc::O_NONBLOCK
            },
    )
}

fn open_at(parent: &File, name: &OsStr, flags: libc::c_int) -> io::Result<File> {
    let name = c_string(name)?;
    // SAFETY: `parent` owns a valid descriptor, `name` is a live NUL-terminated pointer,
    // and `openat` neither retains the pointer nor changes Rust ownership.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: `fd` is a fresh nonnegative descriptor whose ownership transfers here once.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

pub(crate) fn remove_at(parent: &File, name: &OsStr, directory: bool) -> io::Result<()> {
    let name = c_string(name)?;
    let flags = if directory { libc::AT_REMOVEDIR } else { 0 };
    // SAFETY: `parent` owns a valid descriptor, `name` is a live NUL-terminated pointer,
    // and `unlinkat` retains neither the pointer nor descriptor ownership.
    if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), flags) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
