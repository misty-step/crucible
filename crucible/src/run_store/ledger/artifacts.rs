use std::collections::BTreeSet;
#[cfg(target_os = "linux")]
use std::ffi::CStr;
#[cfg(unix)]
use std::ffi::CString;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

use super::model::{
    digest_uri, normalize_digest, ArtifactPath, ArtifactReference, MissingArtifact,
};
#[cfg(unix)]
use super::open_directory_at;
use super::{file_identity, FileIdentity, CAS_TEMP_COUNTER};
use rusqlite::{params, Connection};

#[derive(Debug)]
struct CasDirectory {
    #[cfg(unix)]
    file: File,
    path: PathBuf,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EntryRemoval {
    Missing,
    Removed,
    Replaced,
}

#[cfg(unix)]
fn component_name(name: &OsStr, field: &str) -> Result<CString> {
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        bail!("{field} must be one path component")
    }
    CString::new(name.as_bytes()).with_context(|| format!("{field} contains NUL"))
}

#[cfg(unix)]
fn open_file_at(parent: &File, name: &OsStr) -> std::io::Result<File> {
    let name = CString::new(name.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

#[cfg(unix)]
impl CasDirectory {
    fn from_open(file: &File, path: &Path) -> Result<Self> {
        let file = file.try_clone()?;
        if !file.metadata()?.is_dir() {
            bail!("CAS root {} is not a directory", path.display())
        }
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    fn open(path: &Path) -> Result<Self> {
        let anchor = if path.is_absolute() {
            Path::new("/")
        } else {
            Path::new(".")
        };
        let anchor = CString::new(anchor.as_os_str().as_bytes()).expect("static path has no NUL");
        let fd = unsafe {
            libc::open(
                anchor.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("opening CAS ancestry {}", path.display()));
        }
        let mut file = unsafe { File::from_raw_fd(fd) };
        for component in path.components() {
            let name = match component {
                Component::RootDir | Component::CurDir => continue,
                Component::Normal(name) => name,
                Component::ParentDir => OsStr::new(".."),
                Component::Prefix(_) => bail!("CAS path contains an unsupported prefix"),
            };
            file = open_directory_at(&file, name).with_context(|| {
                format!(
                    "opening CAS directory {} without following symlinks",
                    path.display()
                )
            })?;
        }
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    fn try_clone(&self) -> Result<Self> {
        Ok(Self {
            file: self.file.try_clone()?,
            path: self.path.clone(),
        })
    }

    fn identity(&self) -> Result<FileIdentity> {
        Ok(file_identity(&self.file.metadata()?))
    }

    #[cfg(target_os = "linux")]
    fn entry_names(&self) -> Result<Vec<OsString>> {
        let fd = unsafe { libc::fcntl(self.file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("duplicating CAS directory {}", self.path.display()));
        }
        let stream = unsafe { libc::fdopendir(fd) };
        if stream.is_null() {
            let error = std::io::Error::last_os_error();
            unsafe {
                libc::close(fd);
            }
            return Err(error)
                .with_context(|| format!("reading CAS directory {}", self.path.display()));
        }

        let mut names = Vec::new();
        let result: Result<Vec<OsString>> = loop {
            unsafe {
                *libc::__errno_location() = 0;
            }
            let entry = unsafe { libc::readdir(stream) };
            if entry.is_null() {
                let errno = unsafe { *libc::__errno_location() };
                if errno == 0 {
                    break Ok(names);
                }
                break Err(std::io::Error::from_raw_os_error(errno).into());
            }
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            if name != b"." && name != b".." {
                names.push(OsString::from_vec(name.to_vec()));
            }
        };
        let close_error = if unsafe { libc::closedir(stream) } == 0 {
            None
        } else {
            Some(std::io::Error::last_os_error())
        };
        match (result, close_error) {
            (Err(error), _) => Err(error),
            (Ok(_), Some(error)) => Err(error.into()),
            (Ok(names), None) => Ok(names),
        }
        .with_context(|| format!("reading CAS directory {}", self.path.display()))
    }

    #[cfg(not(target_os = "linux"))]
    fn entry_names(&self) -> Result<Vec<OsString>> {
        fs::read_dir(&self.path)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    fn try_open_entry_directory(&self, name: &OsStr) -> Result<Option<Self>> {
        component_name(name, "CAS directory name")?;
        let path = self.path.join(name);
        match open_directory_at(&self.file, name) {
            Ok(file) => Ok(Some(Self { file, path })),
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    || matches!(
                        error.raw_os_error(),
                        Some(libc::ELOOP) | Some(libc::ENOTDIR)
                    ) =>
            {
                Ok(None)
            }
            Err(error) => {
                Err(error).with_context(|| format!("opening CAS directory {}", path.display()))
            }
        }
    }

    fn entry_is_regular_file(&self, name: &OsStr) -> Result<bool> {
        component_name(name, "CAS object name")?;
        match open_file_at(&self.file, name) {
            Ok(file) => Ok(file.metadata()?.is_file()),
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ELOOP) =>
            {
                Ok(false)
            }
            Err(error) => Err(error)
                .with_context(|| format!("opening CAS object {}", self.path.join(name).display())),
        }
    }

    fn sync(&self, observe: &mut impl FnMut(&Path) -> Result<()>) -> Result<()> {
        self.file
            .sync_all()
            .with_context(|| format!("syncing CAS directory {}", self.path.display()))?;
        observe(&self.path)
    }

    fn open_child(&self, name: &OsStr) -> Result<Self> {
        component_name(name, "CAS directory name")?;
        let path = self.path.join(name);
        let file = open_directory_at(&self.file, name).with_context(|| {
            format!(
                "opening CAS directory {} without following symlinks",
                path.display()
            )
        })?;
        Ok(Self { file, path })
    }

    fn ensure_child(
        &self,
        name: &OsStr,
        observe: &mut impl FnMut(&Path) -> Result<()>,
    ) -> Result<Self> {
        let name = component_name(name, "CAS directory name")?;
        let path = self.path.join(OsStr::from_bytes(name.as_bytes()));
        let created = if unsafe { libc::mkdirat(self.file.as_raw_fd(), name.as_ptr(), 0o755) } == 0
        {
            true
        } else {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                false
            } else {
                return Err(error)
                    .with_context(|| format!("creating CAS directory {}", path.display()));
            }
        };
        let directory = self.open_child(OsStr::from_bytes(name.as_bytes()))?;
        if created {
            self.sync(observe)?;
        }
        Ok(directory)
    }

    fn open_descendant(&self, relative: &Path) -> Result<Self> {
        let mut directory = self.try_clone()?;
        for component in relative.components() {
            match component {
                Component::CurDir => {}
                Component::Normal(name) => directory = directory.open_child(name)?,
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    bail!("CAS descendant contains path traversal")
                }
            }
        }
        Ok(directory)
    }

    fn create_file_new(&self, name: &OsStr) -> std::io::Result<File> {
        let name = CString::new(name.as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL")
        })?;
        let fd = unsafe {
            libc::openat(
                self.file.as_raw_fd(),
                name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(unsafe { File::from_raw_fd(fd) })
        }
    }

    fn open_file(&self, name: &OsStr) -> Result<File> {
        component_name(name, "CAS object name")?;
        let path = self.path.join(name);
        let file = open_file_at(&self.file, name).with_context(|| {
            format!(
                "opening CAS object {} without following symlinks",
                path.display()
            )
        })?;
        if !file.metadata()?.is_file() {
            bail!("CAS object {} is not a regular file", path.display())
        }
        Ok(file)
    }

    fn hard_link(
        &self,
        source_name: &OsStr,
        target: &Self,
        target_name: &OsStr,
    ) -> std::io::Result<()> {
        let source_name = CString::new(source_name.as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL")
        })?;
        let target_name = CString::new(target_name.as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL")
        })?;
        if unsafe {
            libc::linkat(
                self.file.as_raw_fd(),
                source_name.as_ptr(),
                target.file.as_raw_fd(),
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

    fn remove_file_if_identity(
        &self,
        name: &OsStr,
        expected: FileIdentity,
        observe: &mut impl FnMut(&Path) -> Result<()>,
    ) -> Result<EntryRemoval> {
        component_name(name, "CAS object name")?;
        let file = match open_file_at(&self.file, name) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(EntryRemoval::Missing)
            }
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ELOOP) | Some(libc::ENOTDIR)
                ) =>
            {
                return Ok(EntryRemoval::Replaced)
            }
            Err(error) => return Err(error.into()),
        };
        if !file.metadata()?.is_file() || file_identity(&file.metadata()?) != expected {
            return Ok(EntryRemoval::Replaced);
        }
        drop(file);
        let name = component_name(name, "CAS object name")?;
        if unsafe { libc::unlinkat(self.file.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(EntryRemoval::Missing);
            }
            return Err(error.into());
        }
        self.sync(observe)?;
        Ok(EntryRemoval::Removed)
    }

    fn remove_dir_if_identity(
        &self,
        name: &OsStr,
        expected: FileIdentity,
        observe: &mut impl FnMut(&Path) -> Result<()>,
    ) -> Result<EntryRemoval> {
        component_name(name, "CAS directory name")?;
        let directory = match open_directory_at(&self.file, name) {
            Ok(directory) => directory,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(EntryRemoval::Missing)
            }
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ELOOP) | Some(libc::ENOTDIR)
                ) =>
            {
                return Ok(EntryRemoval::Replaced)
            }
            Err(error) => return Err(error.into()),
        };
        if file_identity(&directory.metadata()?) != expected {
            return Ok(EntryRemoval::Replaced);
        }
        drop(directory);
        let name = component_name(name, "CAS directory name")?;
        if unsafe { libc::unlinkat(self.file.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) } != 0
        {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(EntryRemoval::Missing);
            }
            if error.kind() == std::io::ErrorKind::DirectoryNotEmpty {
                return Ok(EntryRemoval::Replaced);
            }
            return Err(error.into());
        }
        self.sync(observe)?;
        Ok(EntryRemoval::Removed)
    }
}

#[cfg(not(unix))]
fn unsupported_cas<T>() -> Result<T> {
    bail!("CAS operations require Unix descriptor-relative filesystem support")
}

#[cfg(not(unix))]
fn unsupported_cas_io<T>() -> std::io::Result<T> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "CAS operations require Unix descriptor-relative filesystem support",
    ))
}

#[cfg(not(unix))]
impl CasDirectory {
    fn open(_path: &Path) -> Result<Self> {
        unsupported_cas()
    }

    fn try_clone(&self) -> Result<Self> {
        unsupported_cas()
    }

    fn identity(&self) -> Result<FileIdentity> {
        unsupported_cas()
    }

    fn entry_names(&self) -> Result<Vec<OsString>> {
        unsupported_cas()
    }

    fn try_open_entry_directory(&self, _name: &OsStr) -> Result<Option<Self>> {
        unsupported_cas()
    }

    fn entry_is_regular_file(&self, _name: &OsStr) -> Result<bool> {
        unsupported_cas()
    }

    fn sync(&self, _observe: &mut impl FnMut(&Path) -> Result<()>) -> Result<()> {
        unsupported_cas()
    }

    fn open_child(&self, _name: &OsStr) -> Result<Self> {
        unsupported_cas()
    }

    fn ensure_child(
        &self,
        _name: &OsStr,
        _observe: &mut impl FnMut(&Path) -> Result<()>,
    ) -> Result<Self> {
        unsupported_cas()
    }

    fn open_descendant(&self, _relative: &Path) -> Result<Self> {
        unsupported_cas()
    }

    fn create_file_new(&self, _name: &OsStr) -> std::io::Result<File> {
        unsupported_cas_io()
    }

    fn open_file(&self, _name: &OsStr) -> Result<File> {
        unsupported_cas()
    }

    fn hard_link(
        &self,
        _source_name: &OsStr,
        _target: &Self,
        _target_name: &OsStr,
    ) -> std::io::Result<()> {
        unsupported_cas_io()
    }

    fn remove_file_if_identity(
        &self,
        _name: &OsStr,
        _expected: FileIdentity,
        _observe: &mut impl FnMut(&Path) -> Result<()>,
    ) -> Result<EntryRemoval> {
        unsupported_cas()
    }

    fn remove_dir_if_identity(
        &self,
        _name: &OsStr,
        _expected: FileIdentity,
        _observe: &mut impl FnMut(&Path) -> Result<()>,
    ) -> Result<EntryRemoval> {
        unsupported_cas()
    }
}

fn open_or_create_cas_root(
    root: &Path,
    observe: &mut impl FnMut(&Path) -> Result<()>,
) -> Result<CasDirectory> {
    let Some(name) = root.file_name() else {
        return CasDirectory::open(root);
    };
    let parent_path = root
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = CasDirectory::open(parent_path).with_context(|| {
        format!(
            "opening CAS root parent {} without following symlinks",
            parent_path.display()
        )
    })?;
    parent.ensure_child(name, observe)
}

#[cfg(test)]
pub(super) fn ensure_cas_staging_ancestry_with_sync(
    root: &Path,
    mut observe: impl FnMut(&Path) -> Result<()>,
) -> Result<()> {
    let root = open_or_create_cas_root(root, &mut observe)?;
    root.ensure_child(OsStr::new(".stage"), &mut observe)?;
    Ok(())
}

fn scan_cas_directory(root: &CasDirectory) -> Result<BTreeSet<String>> {
    let mut found = BTreeSet::new();
    let sha = match root.open_child(OsStr::new("sha256")) {
        Ok(sha) => sha,
        Err(error) if error_is_not_found(&error) => return Ok(found),
        Err(error) => return Err(error),
    };
    for prefix_name in sha.entry_names()? {
        let prefix_text = prefix_name.to_string_lossy();
        if prefix_text.len() != 2 || !prefix_text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let Some(prefix) = sha.try_open_entry_directory(&prefix_name)? else {
            continue;
        };
        for object_name in prefix.entry_names()? {
            if !prefix.entry_is_regular_file(&object_name)? {
                continue;
            }
            let suffix = object_name.to_string_lossy();
            let hex = format!("{prefix_text}{suffix}").to_ascii_lowercase();
            if hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                found.insert(hex);
            }
        }
    }
    Ok(found)
}

pub(super) fn scan_cas_objects_no_follow(root: &Path) -> Result<BTreeSet<String>> {
    let root = match CasDirectory::open(root) {
        Ok(root) => root,
        Err(error) if error_is_not_found(&error) => return Ok(BTreeSet::new()),
        Err(error) => return Err(error),
    };
    scan_cas_directory(&root)
}

#[cfg(unix)]
pub(super) fn scan_open_cas_objects_no_follow(
    directory: &File,
    display_path: &Path,
) -> Result<(Vec<OsString>, BTreeSet<String>)> {
    let root = CasDirectory::from_open(directory, display_path)?;
    Ok((root.entry_names()?, scan_cas_directory(&root)?))
}

#[derive(Debug)]
pub(crate) struct CreatedCasObject {
    digest: String,
    size_bytes: u64,
    staged_path: PathBuf,
    staged_identity: FileIdentity,
    staged_parent_identity: FileIdentity,
    canonical_path: PathBuf,
    canonical_identity: Option<FileIdentity>,
    publication_guard: Option<CasPublicationGuard>,
}

#[derive(Debug)]
struct CasPublicationGuard {
    directory: CasDirectory,
}

impl CasPublicationGuard {
    fn lock(directory: CasDirectory) -> Result<Self> {
        #[cfg(unix)]
        if unsafe { libc::flock(directory.file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| {
                format!(
                    "locking CAS publication directory {}",
                    directory.path.display()
                )
            });
        }
        Ok(Self { directory })
    }

    fn acquire(path: &Path) -> Result<Self> {
        Self::lock(
            CasDirectory::open(path)
                .with_context(|| format!("opening CAS publication directory {}", path.display()))?,
        )
    }
}

fn publication_lock_path(canonical_path: &Path) -> Result<&Path> {
    canonical_path
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .with_context(|| {
            format!(
                "CAS object {} is missing its CAS root",
                canonical_path.display()
            )
        })
}

fn validate_relative_path(path: &Path, field: &str) -> Result<()> {
    if path.is_absolute() {
        bail!("{field} must be relative")
    }
    for component in path.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("{field} contains path traversal")
            }
        }
    }
    if path.as_os_str().is_empty() {
        bail!("{field} must not be empty")
    }
    Ok(())
}

fn ensure_cas_directory_ancestry(
    root: &CasDirectory,
    digest: &str,
    observe: &mut impl FnMut(&Path) -> Result<()>,
) -> Result<CasDirectory> {
    let sha = root.ensure_child(OsStr::new("sha256"), observe)?;
    sha.ensure_child(OsStr::new(&digest[..2]), observe)
}

pub(super) fn cas_path(root: &Path, raw: &str) -> Result<PathBuf> {
    let hex = normalize_digest(raw, "CAS digest")?;
    Ok(root.join("sha256").join(&hex[..2]).join(&hex[2..]))
}

fn hash_open_file(mut file: File) -> Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut size = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size = size
            .checked_add(u64::try_from(read).context("artifact size exceeds u64")?)
            .context("artifact size overflows u64")?;
    }
    Ok((format!("{:x}", hasher.finalize()), size))
}

pub(super) fn hash_file(path: &Path) -> Result<(String, u64)> {
    let file = File::open(path).with_context(|| format!("opening artifact {}", path.display()))?;
    hash_open_file(file)
}

fn verify_open_object(
    directory: &CasDirectory,
    name: &OsStr,
    path: &Path,
    expected: &str,
    expected_size: u64,
) -> Result<()> {
    let file = match directory.open_file(name) {
        Ok(file) => file,
        Err(error) if error_is_not_found(&error) => {
            return Err(error).with_context(|| format!("CAS object {} is missing", path.display()))
        }
        Err(error) => return Err(error),
    };
    let (actual, size) = hash_open_file(file)?;
    if actual != expected || size != expected_size {
        bail!(
            "CAS object {} is corrupt (expected sha256:{expected} / {expected_size}, got sha256:{actual} / {size})",
            path.display()
        )
    }
    Ok(())
}

fn resolve_object_in(root: &CasDirectory, raw: &str, expected_size: u64) -> Result<PathBuf> {
    let digest = normalize_digest(raw, "CAS digest")?;
    let path = cas_path(&root.path, &digest)?;
    let result = (|| -> Result<()> {
        let sha = root.open_child(OsStr::new("sha256"))?;
        let shard = sha.open_child(OsStr::new(&digest[..2]))?;
        verify_open_object(
            &shard,
            OsStr::new(&digest[2..]),
            &path,
            &digest,
            expected_size,
        )
    })();
    match result {
        Ok(()) => Ok(path),
        Err(error) if error_is_not_found(&error) => {
            Err(error).with_context(|| format!("CAS object {} is missing", path.display()))
        }
        Err(error) => Err(error),
    }
}

pub(super) fn resolve_object(root: &Path, raw: &str, expected_size: u64) -> Result<PathBuf> {
    let digest = normalize_digest(raw, "CAS digest")?;
    let root_directory =
        CasDirectory::open(root).with_context(|| format!("opening CAS root {}", root.display()))?;
    resolve_object_in(&root_directory, &digest, expected_size)
}

#[cfg(unix)]
pub(super) fn resolve_open_object(
    directory: &File,
    display_path: &Path,
    raw: &str,
    expected_size: u64,
) -> Result<PathBuf> {
    resolve_object_in(
        &CasDirectory::from_open(directory, display_path)?,
        raw,
        expected_size,
    )
}

fn finish_cas_copy(created: CreatedCasObject) -> Result<(String, u64)> {
    let mut created = [created];
    let result = (|| -> Result<()> {
        publish_staged_objects(&mut created)?;
        remove_staged_objects(&created)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = remove_staged_objects(&created);
        let _ = remove_created_canonical(&created[0]);
        return Err(error);
    }
    Ok((created[0].digest.clone(), created[0].size_bytes))
}

pub(super) fn copy_cas_object(
    source: &Path,
    root: &Path,
    expected_digest: Option<&str>,
    expected_size: Option<u64>,
) -> Result<(String, u64)> {
    finish_cas_copy(stage_cas_object(
        source,
        root,
        expected_digest,
        expected_size,
    )?)
}

#[cfg(unix)]
pub(super) fn copy_cas_object_to_open_directory(
    source: &Path,
    directory: &File,
    display_path: &Path,
    expected_digest: Option<&str>,
    expected_size: Option<u64>,
) -> Result<(String, u64)> {
    let root = CasDirectory::from_open(directory, display_path)?;
    let mut created = stage_cas_object_in(
        source,
        root.try_clone()?,
        expected_digest,
        expected_size,
        &mut |_| Ok(()),
    )?;
    created.publication_guard = Some(CasPublicationGuard::lock(root)?);
    finish_cas_copy(created)
}

fn ignore_cas_observation(_: &Path) -> Result<()> {
    Ok(())
}

fn stage_cas_object(
    source: &Path,
    root: &Path,
    expected_digest: Option<&str>,
    expected_size: Option<u64>,
) -> Result<CreatedCasObject> {
    let mut observe = ignore_cas_observation;
    let root_directory = open_or_create_cas_root(root, &mut observe)?;
    stage_cas_object_in(
        source,
        root_directory,
        expected_digest,
        expected_size,
        &mut observe,
    )
}

fn stage_cas_object_in(
    source: &Path,
    root_directory: CasDirectory,
    expected_digest: Option<&str>,
    expected_size: Option<u64>,
    observe: &mut impl FnMut(&Path) -> Result<()>,
) -> Result<CreatedCasObject> {
    let expected_digest = expected_digest
        .map(|value| normalize_digest(value, "artifact sha256"))
        .transpose()?;
    let staging_directory = root_directory.ensure_child(OsStr::new(".stage"), observe)?;
    let staged_parent_identity = staging_directory.identity()?;
    let (staged_name, staged_path, mut output) = loop {
        let nonce = CAS_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("{}-{nonce}.stage", std::process::id());
        let path = staging_directory.path.join(&name);
        match staging_directory.create_file_new(OsStr::new(&name)) {
            Ok(output) => break (name, path, output),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("creating CAS staging object {}", path.display()))
            }
        }
    };
    let staged_identity = file_identity(&output.metadata()?);
    let result = (|| -> Result<(String, u64, PathBuf)> {
        let mut input =
            File::open(source).with_context(|| format!("opening artifact {}", source.display()))?;
        let mut hasher = Sha256::new();
        let mut size = 0_u64;
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let read = input.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            output.write_all(&buffer[..read])?;
            size = size
                .checked_add(u64::try_from(read).context("artifact size exceeds u64")?)
                .context("artifact size overflows u64")?;
        }
        output.flush()?;
        output.sync_all()?;
        drop(output);
        staging_directory.sync(observe)?;
        let actual = format!("{:x}", hasher.finalize());
        if let Some(expected) = expected_digest.as_deref() {
            if actual != expected {
                bail!(
                    "artifact {} digest mismatch: expected {expected}, got {actual}",
                    source.display()
                )
            }
        }
        if let Some(expected) = expected_size {
            if expected != size {
                bail!(
                    "artifact {} size mismatch: expected {expected}, got {size}",
                    source.display()
                )
            }
        }
        verify_open_object(
            &staging_directory,
            OsStr::new(&staged_name),
            &staged_path,
            &actual,
            size,
        )?;
        let canonical_path = cas_path(&root_directory.path, &actual)?;
        Ok((actual, size, canonical_path))
    })();
    match result {
        Ok((digest, size_bytes, canonical_path)) => Ok(CreatedCasObject {
            digest,
            size_bytes,
            staged_path,
            staged_identity,
            staged_parent_identity,
            canonical_path,
            canonical_identity: None,
            publication_guard: None,
        }),
        Err(error) => {
            let _ = staging_directory.remove_file_if_identity(
                OsStr::new(&staged_name),
                staged_identity,
                &mut |_| Ok(()),
            );
            let _ = root_directory.remove_dir_if_identity(
                OsStr::new(".stage"),
                staged_parent_identity,
                &mut |_| Ok(()),
            );
            Err(error)
        }
    }
}

fn stage_existing_cas_object(
    root: &Path,
    expected_digest: &str,
    expected_size: Option<u64>,
) -> Result<CreatedCasObject> {
    let expected = normalize_digest(expected_digest, "artifact sha256")?;
    let canonical_path = cas_path(root, &expected)?;
    let opened = (|| -> Result<(CasDirectory, File)> {
        let root_directory = CasDirectory::open(root)
            .with_context(|| format!("opening CAS root {}", root.display()))?;
        let sha = root_directory.open_child(OsStr::new("sha256"))?;
        let shard = sha.open_child(OsStr::new(&expected[..2]))?;
        let canonical_file = shard.open_file(OsStr::new(&expected[2..]))?;
        Ok((shard, canonical_file))
    })();
    let (shard, canonical_file) = match opened {
        Ok(opened) => opened,
        Err(error) if error_is_not_found(&error) => {
            return Err(error).with_context(|| {
                format!(
                    "canonical CAS object {} is missing",
                    canonical_path.display()
                )
            })
        }
        Err(error) => return Err(error),
    };
    let canonical_name = OsStr::new(&expected[2..]);
    let canonical_identity = file_identity(&canonical_file.metadata()?);
    let (actual, size) = hash_open_file(canonical_file)?;
    match expected_size {
        Some(expected_size) if actual != expected || size != expected_size => {
            bail!(
                "CAS object {} is corrupt (expected sha256:{expected} / {expected_size}, got sha256:{actual} / {size})",
                canonical_path.display()
            )
        }
        None if actual != expected => {
            bail!(
                "CAS object {} is corrupt (expected sha256:{expected}, got sha256:{actual})",
                canonical_path.display()
            )
        }
        _ => {}
    }
    let (staged_name, staged_path) = loop {
        let nonce = CAS_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!(".{}-{}-{nonce}.stage", &expected[2..], std::process::id());
        let path = shard.path.join(&name);
        match shard.hard_link(canonical_name, &shard, OsStr::new(&name)) {
            Ok(()) => break (name, path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(error).with_context(|| {
                    format!(
                        "canonical CAS object {} is missing",
                        canonical_path.display()
                    )
                })
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("staging canonical CAS object {}", canonical_path.display())
                })
            }
        }
    };
    shard.sync(&mut |_| Ok(()))?;
    let staged_file = shard.open_file(OsStr::new(&staged_name))?;
    let staged_identity = file_identity(&staged_file.metadata()?);
    if staged_identity != canonical_identity {
        let _ =
            shard.remove_file_if_identity(OsStr::new(&staged_name), staged_identity, &mut |_| {
                Ok(())
            });
        bail!(
            "canonical CAS object {} changed while staging",
            canonical_path.display()
        )
    }
    Ok(CreatedCasObject {
        digest: expected,
        size_bytes: size,
        staged_path,
        staged_identity,
        staged_parent_identity: shard.identity()?,
        canonical_path,
        canonical_identity: None,
        publication_guard: None,
    })
}

pub(super) fn verify_artifact_references(
    cas_root: &Path,
    references: &[ArtifactReference],
) -> Result<()> {
    for reference in references {
        let digest = normalize_digest(&reference.sha256, "stored artifact sha256")?;
        if reference.cas_uri != digest_uri(&digest) {
            bail!("stored artifact {} URI does not match its digest", digest)
        }
        resolve_object(cas_root, &digest, reference.size_bytes).map_err(|error| {
            let message = format!("verifying stored artifact {digest}: {error}");
            error.context(message)
        })?;
    }
    Ok(())
}

fn artifact_reference(
    artifact: &ArtifactPath,
    sha256: String,
    size_bytes: u64,
    source_name: String,
) -> ArtifactReference {
    let cas_uri = digest_uri(&sha256);
    ArtifactReference {
        kind: artifact.kind.clone(),
        sha256,
        size_bytes,
        media_type: artifact
            .media_type
            .clone()
            .unwrap_or_else(|| "application/octet-stream".to_string()),
        cas_uri,
        source_name: Some(source_name),
        required: artifact.required,
    }
}

pub(super) fn ingest_artifacts(
    source_root: &Path,
    cas_root: &Path,
    paths: &[ArtifactPath],
    created: &mut Vec<CreatedCasObject>,
) -> Result<(Vec<ArtifactReference>, Vec<MissingArtifact>)> {
    if paths.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let source_root_path = source_root.to_path_buf();
    let canonical_source_root = match fs::canonicalize(source_root) {
        Ok(path) => Some(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "canonicalizing artifact source root {}",
                    source_root.display()
                )
            })
        }
    };
    let mut references = Vec::new();
    let mut missing = Vec::new();
    for artifact in paths {
        validate_relative_path(&artifact.path, "artifact path")?;
        let source = source_root_path.join(&artifact.path);
        let source_name = artifact.path.to_string_lossy().into_owned();
        let staged = match fs::canonicalize(&source) {
            Ok(resolved) => {
                if let Some(root) = canonical_source_root.as_deref() {
                    if !resolved.starts_with(root) {
                        bail!("artifact {} escapes source root", artifact.path.display())
                    }
                }
                Some(stage_cas_object(
                    &resolved,
                    cas_root,
                    artifact.expected_sha256.as_deref(),
                    None,
                )?)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(expected) = artifact.expected_sha256.as_deref() {
                    Some(
                        stage_existing_cas_object(cas_root, expected, None).map_err(|error| {
                            let message = format!(
                                "reusing CAS artifact {expected} for missing source {}: {error}",
                                source.display()
                            );
                            error.context(message)
                        })?,
                    )
                } else if !artifact.required {
                    missing.push(MissingArtifact {
                        kind: artifact.kind.clone(),
                        path: source_name.clone(),
                        reason: "optional artifact is missing".to_string(),
                    });
                    None
                } else {
                    return Err(error)
                        .with_context(|| format!("resolving artifact {}", source.display()));
                }
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("resolving artifact {}", source.display()));
            }
        };
        if let Some(staged) = staged {
            let digest = staged.digest.clone();
            let size_bytes = staged.size_bytes;
            created.push(staged);
            references.push(artifact_reference(
                artifact,
                digest,
                size_bytes,
                source_name,
            ));
        }
    }
    Ok((references, missing))
}

/// Return the default CAS directory paired with a ledger database.
pub(crate) fn artifacts_root(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("crucible-artifacts")
}

/// Stage report artifacts before the caller opens its SQLite writer transaction.
pub(crate) fn stage_artifacts(
    db_path: &Path,
    paths: &[ArtifactPath],
    created: &mut Vec<CreatedCasObject>,
) -> Result<Vec<ArtifactReference>> {
    let cas_root = artifacts_root(db_path);
    paths
        .iter()
        .map(|artifact| {
            let source = fs::canonicalize(&artifact.path)
                .with_context(|| format!("resolving artifact {}", artifact.path.display()))?;
            let staged = stage_cas_object(
                &source,
                &cas_root,
                artifact.expected_sha256.as_deref(),
                None,
            )?;
            let digest = staged.digest.clone();
            let size_bytes = staged.size_bytes;
            created.push(staged);
            Ok(artifact_reference(
                artifact,
                digest,
                size_bytes,
                artifact.path.display().to_string(),
            ))
        })
        .collect()
}

/// Publish private stages before the caller opens its short writer transaction.
pub(crate) fn publish_staged_objects(created: &mut [CreatedCasObject]) -> Result<()> {
    publish_staged_objects_with_sync(created, |_| Ok(()))
}

pub(super) fn publish_staged_objects_with_sync(
    created: &mut [CreatedCasObject],
    mut observe: impl FnMut(&Path) -> Result<()>,
) -> Result<()> {
    if created.is_empty() {
        return Ok(());
    }
    let lock_path = publication_lock_path(&created[0].canonical_path)?.to_path_buf();
    for object in &created[1..] {
        let object_lock_path = publication_lock_path(&object.canonical_path)?;
        if object_lock_path != lock_path {
            bail!("CAS publication cannot span multiple roots")
        }
    }
    if created[0].publication_guard.is_none() {
        created[0].publication_guard = Some(CasPublicationGuard::acquire(&lock_path)?);
    }
    let root = created[0]
        .publication_guard
        .as_ref()
        .context("CAS publication guard is missing")?
        .directory
        .try_clone()?;
    for object in created {
        let shard = ensure_cas_directory_ancestry(&root, &object.digest, &mut observe)?;
        let staged_parent_path = object
            .staged_path
            .parent()
            .with_context(|| format!("CAS stage {} has no parent", object.staged_path.display()))?;
        let staged_relative = staged_parent_path
            .strip_prefix(&lock_path)
            .with_context(|| {
                format!(
                    "CAS stage {} is outside root {}",
                    object.staged_path.display(),
                    lock_path.display()
                )
            })?;
        let staged_parent = root.open_descendant(staged_relative)?;
        if staged_parent.identity()? != object.staged_parent_identity {
            bail!(
                "CAS staging directory {} was replaced",
                staged_parent_path.display()
            )
        }
        let staged_name = object
            .staged_path
            .file_name()
            .with_context(|| format!("CAS stage {} has no name", object.staged_path.display()))?;
        let staged_file = staged_parent.open_file(staged_name)?;
        if file_identity(&staged_file.metadata()?) != object.staged_identity {
            bail!(
                "CAS staging object {} was replaced",
                object.staged_path.display()
            )
        }
        let canonical_name = OsStr::new(&object.digest[2..]);
        match staged_parent.hard_link(staged_name, &shard, canonical_name) {
            Ok(()) => {
                object.canonical_identity = Some(object.staged_identity);
                let canonical_file = shard.open_file(canonical_name)?;
                let canonical_identity = file_identity(&canonical_file.metadata()?);
                object.canonical_identity = Some(canonical_identity);
                if canonical_identity != object.staged_identity {
                    let removed = shard.remove_file_if_identity(
                        canonical_name,
                        canonical_identity,
                        &mut observe,
                    )?;
                    if removed != EntryRemoval::Replaced {
                        object.canonical_identity = None;
                    }
                    bail!(
                        "CAS staging object {} changed during publication",
                        object.staged_path.display()
                    )
                }
                shard.sync(&mut observe)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                verify_open_object(
                    &shard,
                    canonical_name,
                    &object.canonical_path,
                    &object.digest,
                    object.size_bytes,
                )?;
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("publishing CAS object {}", object.canonical_path.display())
                })
            }
        }
    }
    Ok(())
}

fn error_is_not_found(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    })
}

fn created_root(created: &[CreatedCasObject]) -> Result<(PathBuf, CasDirectory)> {
    let first = created.first().context("CAS object set is empty")?;
    let root_path = publication_lock_path(&first.canonical_path)?.to_path_buf();
    for object in &created[1..] {
        if publication_lock_path(&object.canonical_path)? != root_path {
            bail!("CAS object set cannot span multiple roots")
        }
    }
    let root = if let Some(guard) = first.publication_guard.as_ref() {
        guard.directory.try_clone()?
    } else {
        CasDirectory::open(&root_path)?
    };
    Ok((root_path, root))
}

pub(crate) fn remove_staged_objects(created: &[CreatedCasObject]) -> Result<()> {
    if created.is_empty() {
        return Ok(());
    }
    let (root_path, root) = created_root(created)?;
    for object in created {
        let parent_path = object
            .staged_path
            .parent()
            .with_context(|| format!("CAS stage {} has no parent", object.staged_path.display()))?;
        let relative = parent_path.strip_prefix(&root_path).with_context(|| {
            format!(
                "CAS stage {} is outside root {}",
                object.staged_path.display(),
                root_path.display()
            )
        })?;
        let parent = match root.open_descendant(relative) {
            Ok(parent) => parent,
            Err(error) if error_is_not_found(&error) => continue,
            Err(error) => return Err(error),
        };
        if parent.identity()? != object.staged_parent_identity {
            continue;
        }
        let name = object
            .staged_path
            .file_name()
            .with_context(|| format!("CAS stage {} has no name", object.staged_path.display()))?;
        parent.remove_file_if_identity(name, object.staged_identity, &mut |_| Ok(()))?;
        if relative == Path::new(".stage") {
            root.remove_dir_if_identity(
                OsStr::new(".stage"),
                object.staged_parent_identity,
                &mut |_| Ok(()),
            )?;
        }
    }
    Ok(())
}

fn remove_created_canonical_at(root: &CasDirectory, object: &CreatedCasObject) -> Result<()> {
    let Some(expected) = object.canonical_identity else {
        return Ok(());
    };
    let sha = match root.open_child(OsStr::new("sha256")) {
        Ok(sha) => sha,
        Err(error) if error_is_not_found(&error) => return Ok(()),
        Err(error) => return Err(error),
    };
    let shard = match sha.open_child(OsStr::new(&object.digest[..2])) {
        Ok(shard) => shard,
        Err(error) if error_is_not_found(&error) => return Ok(()),
        Err(error) => return Err(error),
    };
    shard.remove_file_if_identity(OsStr::new(&object.digest[2..]), expected, &mut |_| Ok(()))?;
    Ok(())
}

fn remove_created_canonical(object: &CreatedCasObject) -> Result<()> {
    let root_path = publication_lock_path(&object.canonical_path)?;
    let root = if let Some(guard) = object.publication_guard.as_ref() {
        guard.directory.try_clone()?
    } else {
        CasDirectory::open(root_path)?
    };
    remove_created_canonical_at(&root, object)
}

/// Remove private stages and unreferenced canonical objects created by this operation.
pub(crate) fn cleanup_created_objects(db_path: &Path, created: &[CreatedCasObject]) -> Result<()> {
    if created.is_empty() {
        return Ok(());
    }
    if created[0].publication_guard.is_none()
        && created
            .iter()
            .any(|object| object.canonical_identity.is_some())
    {
        bail!("CAS cleanup is missing its publication guard")
    }
    remove_staged_objects(created)?;
    let unreferenced = {
        let conn = Connection::open(db_path)
            .with_context(|| format!("opening ledger for CAS cleanup {}", db_path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .context("setting CAS cleanup sqlite busy_timeout")?;
        let mut unreferenced = Vec::new();
        for object in created {
            if object.canonical_identity.is_none() {
                continue;
            }
            let referenced: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM eval_artifacts WHERE sha256 = ?1)",
                params![object.digest],
                |row| row.get(0),
            )?;
            if !referenced {
                unreferenced.push(object);
            }
        }
        unreferenced
    };
    let (_, root) = created_root(created)?;
    for object in unreferenced {
        remove_created_canonical_at(&root, object)?;
    }
    Ok(())
}
