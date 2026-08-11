use std::ffi::{OsStr, OsString};
#[cfg(all(unix, not(target_os = "linux")))]
use std::fs;
use std::fs::File;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};

#[cfg(target_os = "linux")]
use super::super::filesystem::entry_names;
#[cfg(unix)]
use super::super::filesystem::{
    component_name, create_directory_at, create_file_at, link_at, open_directory,
    open_directory_at, open_file_at, remove_at, sync_directory,
};
use super::super::filesystem::{file_identity, FileIdentity};

#[derive(Debug)]
pub(super) struct CasDirectory {
    #[cfg(unix)]
    pub(super) file: File,
    pub(super) path: PathBuf,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum EntryRemoval {
    Missing,
    Removed,
    Replaced,
}

#[cfg(unix)]
impl CasDirectory {
    pub(super) fn from_open(file: &File, path: &Path) -> Result<Self> {
        let file = file.try_clone()?;
        if !file.metadata()?.is_dir() {
            bail!("CAS root {} is not a directory", path.display())
        }
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    pub(super) fn open(path: &Path) -> Result<Self> {
        let anchor = if path.is_absolute() {
            Path::new("/")
        } else {
            Path::new(".")
        };
        let mut file = open_directory(anchor)
            .with_context(|| format!("opening CAS ancestry {}", path.display()))?;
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

    pub(super) fn try_clone(&self) -> Result<Self> {
        Ok(Self {
            file: self.file.try_clone()?,
            path: self.path.clone(),
        })
    }

    pub(super) fn identity(&self) -> Result<FileIdentity> {
        Ok(file_identity(&self.file.metadata()?))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn entry_names(&self) -> Result<Vec<OsString>> {
        entry_names(&self.file)
            .with_context(|| format!("reading CAS directory {}", self.path.display()))
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn entry_names(&self) -> Result<Vec<OsString>> {
        fs::read_dir(&self.path)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub(super) fn try_open_entry_directory(&self, name: &OsStr) -> Result<Option<Self>> {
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

    pub(super) fn entry_is_regular_file(&self, name: &OsStr) -> Result<bool> {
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

    pub(super) fn sync(&self, observe: &mut impl FnMut(&Path) -> Result<()>) -> Result<()> {
        sync_directory(&self.file, &self.path, "CAS")?;
        observe(&self.path)
    }

    pub(super) fn open_child(&self, name: &OsStr) -> Result<Self> {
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

    pub(super) fn ensure_child(
        &self,
        name: &OsStr,
        observe: &mut impl FnMut(&Path) -> Result<()>,
    ) -> Result<Self> {
        component_name(name, "CAS directory name")?;
        let path = self.path.join(name);
        let created = match create_directory_at(&self.file, name, 0o755) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("creating CAS directory {}", path.display()))
            }
        };
        let directory = self.open_child(name)?;
        if created {
            self.sync(observe)?;
        }
        Ok(directory)
    }

    pub(super) fn open_descendant(&self, relative: &Path) -> Result<Self> {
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

    pub(super) fn create_file_new(&self, name: &OsStr) -> std::io::Result<File> {
        create_file_at(&self.file, name)
    }

    pub(super) fn open_file(&self, name: &OsStr) -> Result<File> {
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

    pub(super) fn hard_link(
        &self,
        source_name: &OsStr,
        target: &Self,
        target_name: &OsStr,
    ) -> std::io::Result<()> {
        link_at(&self.file, source_name, &target.file, target_name)
    }

    pub(super) fn remove_file_if_identity(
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
        match remove_at(&self.file, name, false) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(EntryRemoval::Missing)
            }
            Err(error) => return Err(error.into()),
        }
        self.sync(observe)?;
        Ok(EntryRemoval::Removed)
    }

    pub(super) fn remove_dir_if_identity(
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
        match remove_at(&self.file, name, true) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(EntryRemoval::Missing)
            }
            Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                return Ok(EntryRemoval::Replaced)
            }
            Err(error) => return Err(error.into()),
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
    pub(super) fn open(_path: &Path) -> Result<Self> {
        unsupported_cas()
    }

    pub(super) fn try_clone(&self) -> Result<Self> {
        unsupported_cas()
    }

    pub(super) fn identity(&self) -> Result<FileIdentity> {
        unsupported_cas()
    }

    pub(super) fn entry_names(&self) -> Result<Vec<OsString>> {
        unsupported_cas()
    }

    pub(super) fn try_open_entry_directory(&self, _name: &OsStr) -> Result<Option<Self>> {
        unsupported_cas()
    }

    pub(super) fn entry_is_regular_file(&self, _name: &OsStr) -> Result<bool> {
        unsupported_cas()
    }

    pub(super) fn sync(&self, _observe: &mut impl FnMut(&Path) -> Result<()>) -> Result<()> {
        unsupported_cas()
    }

    pub(super) fn open_child(&self, _name: &OsStr) -> Result<Self> {
        unsupported_cas()
    }

    pub(super) fn ensure_child(
        &self,
        _name: &OsStr,
        _observe: &mut impl FnMut(&Path) -> Result<()>,
    ) -> Result<Self> {
        unsupported_cas()
    }

    pub(super) fn open_descendant(&self, _relative: &Path) -> Result<Self> {
        unsupported_cas()
    }

    pub(super) fn create_file_new(&self, _name: &OsStr) -> std::io::Result<File> {
        unsupported_cas_io()
    }

    pub(super) fn open_file(&self, _name: &OsStr) -> Result<File> {
        unsupported_cas()
    }

    pub(super) fn hard_link(
        &self,
        _source_name: &OsStr,
        _target: &Self,
        _target_name: &OsStr,
    ) -> std::io::Result<()> {
        unsupported_cas_io()
    }

    pub(super) fn remove_file_if_identity(
        &self,
        _name: &OsStr,
        _expected: FileIdentity,
        _observe: &mut impl FnMut(&Path) -> Result<()>,
    ) -> Result<EntryRemoval> {
        unsupported_cas()
    }

    pub(super) fn remove_dir_if_identity(
        &self,
        _name: &OsStr,
        _expected: FileIdentity,
        _observe: &mut impl FnMut(&Path) -> Result<()>,
    ) -> Result<EntryRemoval> {
        unsupported_cas()
    }
}
