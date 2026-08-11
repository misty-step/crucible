use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata, OpenOptions};
use std::path::{Component, Path};

#[cfg(unix)]
use crate::unix_fs::{self, metadata_at_no_follow};
#[cfg(unix)]
pub(super) use crate::unix_fs::{open_directory_at, open_entry_at, open_file_at, remove_at};
use anyhow::{bail, Context, Result};

#[cfg(target_os = "linux")]
use std::ffi::CStr;
#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStringExt;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct FileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    kind: u32,
    #[cfg(unix)]
    changed_seconds: i64,
    #[cfg(unix)]
    changed_nanoseconds: i64,
}

pub(super) fn file_identity(metadata: &Metadata) -> FileIdentity {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (changed_seconds, changed_nanoseconds) = if metadata.is_file() {
            (metadata.ctime(), metadata.ctime_nsec())
        } else {
            (0, 0)
        };

        FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
            kind: metadata.mode() & libc::S_IFMT,
            changed_seconds,
            changed_nanoseconds,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        FileIdentity {}
    }
}

#[cfg(unix)]
pub(super) fn c_string(value: &OsStr, field: &str) -> Result<CString> {
    unix_fs::c_string(value).with_context(|| format!("{field} contains NUL"))
}

#[cfg(unix)]
pub(super) fn component_name(name: &OsStr, field: &str) -> Result<CString> {
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        bail!("{field} must be one path component")
    }
    c_string(name, field)
}

#[cfg(unix)]
pub(super) fn entry_exists_at(parent: &File, name: &OsStr) -> std::io::Result<bool> {
    match metadata_at_no_follow(parent, name) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
pub(super) fn open_directory(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
    options.open(path)
}

#[cfg(unix)]
pub(super) fn open_file_no_follow(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    options.open(path)
}

#[cfg(unix)]
fn open_directory_no_follow(path: &Path) -> std::io::Result<File> {
    let anchor = if path.is_absolute() {
        Path::new("/")
    } else {
        Path::new(".")
    };
    let mut directory = open_directory(anchor)?;
    for component in path.components() {
        let name = match component {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(name) => name,
            Component::ParentDir => OsStr::new(".."),
            Component::Prefix(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "path contains an unsupported prefix",
                ))
            }
        };
        directory = open_directory_at(&directory, name)?;
    }
    Ok(directory)
}

#[cfg(unix)]
fn open_regular_file_at(directory: &File, name: &OsStr, path: &Path) -> std::io::Result<File> {
    let file = open_file_at(directory, name)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ))
    }
}

#[cfg(unix)]
pub(super) fn open_regular_file_no_follow(path: &Path) -> std::io::Result<File> {
    let name = path.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "file path must name one file",
        )
    })?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let directory = open_directory_no_follow(parent)?;
    open_regular_file_at(&directory, name, path)
}

#[cfg(not(unix))]
pub(super) fn open_regular_file_no_follow(_path: &Path) -> std::io::Result<File> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "CAS operations require Unix descriptor-relative filesystem support",
    ))
}

#[cfg(unix)]
pub(super) fn open_regular_file_beneath(root: &Path, relative: &Path) -> std::io::Result<File> {
    if relative.is_absolute() || relative.as_os_str().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "artifact path must be a non-empty relative path",
        ));
    }
    let name = relative.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "artifact path must name one file",
        )
    })?;
    let mut directory = open_directory_no_follow(root)?;
    if let Some(parent) = relative.parent() {
        for component in parent.components() {
            match component {
                Component::CurDir => {}
                Component::Normal(name) => {
                    directory = open_directory_at(&directory, name)?;
                }
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "artifact path contains path traversal",
                    ))
                }
            }
        }
    }
    open_regular_file_at(&directory, name, relative)
}

#[cfg(not(unix))]
pub(super) fn open_regular_file_beneath(_root: &Path, _relative: &Path) -> std::io::Result<File> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "CAS operations require Unix descriptor-relative filesystem support",
    ))
}

#[cfg(unix)]
pub(super) fn create_file_at(parent: &File, name: &OsStr) -> std::io::Result<File> {
    let name = unix_fs::c_string(name)?;
    // SAFETY: `parent` owns a valid descriptor, `name` is a live NUL-terminated pointer,
    // and `openat` retains neither the pointer nor descriptor ownership.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        // SAFETY: `fd` is a fresh nonnegative descriptor whose ownership transfers here once.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

#[cfg(unix)]
pub(super) fn create_directory_at(
    parent: &File,
    name: &OsStr,
    mode: libc::mode_t,
) -> std::io::Result<()> {
    let name = unix_fs::c_string(name)?;
    // SAFETY: `parent` owns a valid descriptor, `name` is a live NUL-terminated pointer,
    // and `mkdirat` retains neither the pointer nor descriptor ownership.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), mode) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(unix)]
pub(super) fn link_at(
    source_parent: &File,
    source_name: &OsStr,
    target_parent: &File,
    target_name: &OsStr,
) -> std::io::Result<()> {
    let source_name = unix_fs::c_string(source_name)?;
    let target_name = unix_fs::c_string(target_name)?;
    // SAFETY: Both files own valid directory descriptors, both names are live
    // NUL-terminated pointers, and `linkat` retains no pointer or descriptor ownership.
    if unsafe {
        libc::linkat(
            source_parent.as_raw_fd(),
            source_name.as_ptr(),
            target_parent.as_raw_fd(),
            target_name.as_ptr(),
            0,
        )
    } == 0
    {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(unix)]
pub(super) fn lock_exclusive(file: &File) -> std::io::Result<()> {
    // SAFETY: `file` owns a valid descriptor for this call, and `flock` neither
    // accesses pointers nor changes descriptor ownership.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
pub(super) fn rename_noreplace_at(
    source_parent: &File,
    source_name: &OsStr,
    target_parent: &File,
    target_name: &OsStr,
) -> std::io::Result<()> {
    let source_name = unix_fs::c_string(source_name)?;
    let target_name = unix_fs::c_string(target_name)?;
    // SAFETY: Both files own valid directory descriptors, both names are live
    // NUL-terminated pointers, and `renameat2` retains no pointer or descriptor ownership.
    if unsafe {
        libc::renameat2(
            source_parent.as_raw_fd(),
            source_name.as_ptr(),
            target_parent.as_raw_fd(),
            target_name.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } == 0
    {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

pub(super) fn sync_directory(directory: &File, path: &Path, subject: &str) -> Result<()> {
    directory
        .sync_all()
        .with_context(|| format!("syncing {subject} directory {}", path.display()))
}

fn sync_directory_path(path: &Path, subject: &str) -> Result<()> {
    OpenOptions::new()
        .read(true)
        .open(path)
        .with_context(|| format!("opening {subject} {} for sync", path.display()))?
        .sync_all()
        .with_context(|| format!("syncing {subject} {}", path.display()))
}

pub(super) fn sync_parent_directory(path: &Path) -> Result<()> {
    sync_directory_path(
        path.parent().unwrap_or_else(|| Path::new(".")),
        "parent directory",
    )
}

#[cfg(target_os = "linux")]
pub(super) fn entry_names(directory: &File) -> std::io::Result<Vec<OsString>> {
    // SAFETY: `directory` owns a valid descriptor, and `fcntl` creates an independently
    // owned duplicate without consuming the original descriptor.
    let fd = unsafe { libc::fcntl(directory.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a valid owned duplicate; success transfers its ownership to `stream`,
    // while failure leaves ownership here for the explicit `close` below.
    let stream = unsafe { libc::fdopendir(fd) };
    if stream.is_null() {
        let error = std::io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so `fd` remains owned here and is closed exactly once.
        unsafe {
            libc::close(fd);
        }
        return Err(error);
    }

    let mut names = Vec::new();
    let result = loop {
        // SAFETY: `__errno_location` returns writable thread-local initialized errno storage.
        unsafe {
            *libc::__errno_location() = 0;
        }
        // SAFETY: `stream` is open and exclusively used by this loop; `readdir` retains ownership.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            // SAFETY: `__errno_location` returns readable thread-local initialized errno storage.
            let errno = unsafe { *libc::__errno_location() };
            if errno == 0 {
                break Ok(names);
            }
            break Err(std::io::Error::from_raw_os_error(errno));
        }
        // SAFETY: A nonnull `readdir` result contains an inline NUL-terminated `d_name`;
        // this borrow ends before the next `readdir` call or `closedir`.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if name != b"." && name != b".." {
            names.push(OsString::from_vec(name.to_vec()));
        }
    };
    // SAFETY: `stream` remains open and owned here; `closedir` consumes it and closes
    // its transferred duplicate descriptor exactly once.
    let close_error = if unsafe { libc::closedir(stream) } == 0 {
        None
    } else {
        Some(std::io::Error::last_os_error())
    };
    match (result, close_error) {
        (Err(error), _) => Err(error),
        (Ok(_), Some(error)) => Err(error),
        (Ok(names), None) => Ok(names),
    }
}
