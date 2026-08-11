#[cfg(target_os = "linux")]
use std::ffi::{OsStr, OsString};
#[cfg(target_os = "linux")]
use std::fs::File;
#[cfg(target_os = "linux")]
use std::io::ErrorKind;
use std::io::Write;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::unix::fs::MetadataExt;
#[cfg(target_os = "linux")]
use std::path::Component;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering;

use anyhow::{bail, Context, Result};
#[cfg(target_os = "linux")]
use rusqlite::{Connection, OpenFlags, TransactionBehavior};

#[cfg(target_os = "linux")]
use super::super::artifacts::{cas_path, copy_cas_object_to_open_directory};
#[cfg(target_os = "linux")]
use super::super::filesystem::{
    component_name, create_directory_at, create_file_at, entry_exists_at, file_identity, link_at,
    open_directory, open_directory_at, open_entry_at, open_file_at, open_file_no_follow, remove_at,
    rename_noreplace_at, sync_directory, FileIdentity,
};
#[cfg(target_os = "linux")]
use super::super::model::normalize_digest;
#[cfg(target_os = "linux")]
use super::super::CAS_TEMP_COUNTER;
#[cfg(target_os = "linux")]
use super::restore_validation::{
    load_backup, restore_report, validate_artifacts_against_manifest,
    validate_database_against_manifest, validate_open_artifacts_against_manifest,
    validate_open_database_against_manifest,
};
#[cfg(target_os = "linux")]
use super::verification::verify_open_cas;
#[cfg(target_os = "linux")]
use super::BackupManifest;
use super::RestoreReport;

#[cfg(target_os = "linux")]
fn sqlite_fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(target_os = "linux")]
fn absolute_target_path(path: &Path) -> Result<PathBuf> {
    if path
        .components()
        .any(|component| component == Component::ParentDir)
    {
        bail!(
            "restore target {} must not contain parent traversal",
            path.display()
        )
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::from("/");
    for component in absolute.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => normalized.push(name),
            Component::ParentDir => unreachable!("parent traversal rejected above"),
            Component::Prefix(_) => {
                bail!("restore target {} has an invalid prefix", path.display())
            }
        }
    }
    if normalized.file_name().is_none() {
        bail!("restore target {} has no file name", path.display())
    }
    Ok(normalized)
}

#[cfg(target_os = "linux")]
struct RestoreTarget {
    display_path: PathBuf,
    parent_path: PathBuf,
    parent: File,
}

#[cfg(target_os = "linux")]
impl RestoreTarget {
    fn name(&self) -> &OsStr {
        self.display_path
            .file_name()
            .expect("validated restore target has a file name")
    }

    fn validate_no_sqlite_sidecars(&self) -> Result<()> {
        for suffix in ["-journal", "-wal", "-shm"] {
            let mut sidecar_name = self.name().to_os_string();
            sidecar_name.push(suffix);
            let sidecar_path = self.display_path.with_file_name(&sidecar_name);
            if entry_exists_at(&self.parent, &sidecar_name).with_context(|| {
                format!(
                    "checking restore destination SQLite sidecar {}",
                    sidecar_path.display()
                )
            })? {
                bail!(
                    "restore destination SQLite sidecar {} already exists",
                    sidecar_path.display()
                )
            }
        }
        Ok(())
    }

    fn validate_no_effective_sqlite_sidecars(&self) -> Result<()> {
        let mut journal_name = self.name().to_os_string();
        journal_name.push("-journal");
        if entry_exists_at(&self.parent, &journal_name)? {
            let journal_path = self.display_path.with_file_name(&journal_name);
            bail!(
                "restore destination SQLite sidecar {} already exists",
                journal_path.display()
            )
        }

        let mut wal_name = self.name().to_os_string();
        wal_name.push("-wal");
        if entry_exists_at(&self.parent, &wal_name)? {
            let wal_path = self.display_path.with_file_name(&wal_name);
            let wal = open_file_at(&self.parent, &wal_name)
                .with_context(|| format!("opening SQLite WAL {}", wal_path.display()))?;
            if !wal.metadata()?.is_file() || wal.metadata()?.len() != 0 {
                bail!(
                    "restore destination SQLite sidecar {} already exists",
                    wal_path.display()
                )
            }
        }

        let mut shm_name = self.name().to_os_string();
        shm_name.push("-shm");
        if entry_exists_at(&self.parent, &shm_name)? {
            let shm_path = self.display_path.with_file_name(&shm_name);
            let shm = open_file_at(&self.parent, &shm_name)
                .with_context(|| format!("opening SQLite shared memory {}", shm_path.display()))?;
            if !shm.metadata()?.is_file() {
                bail!(
                    "restore destination SQLite sidecar {} already exists",
                    shm_path.display()
                )
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn prepare_restore_target_with_sync<F>(
    path: &Path,
    create_parents: bool,
    sync: &mut F,
) -> Result<RestoreTarget>
where
    F: FnMut(&File, &Path) -> Result<()>,
{
    let display_path = absolute_target_path(path)?;
    let parent_path = display_path
        .parent()
        .context("restore target has no parent")?
        .to_path_buf();
    let mut directory = open_directory(Path::new("/")).context("opening restore directory /")?;
    let mut directory_path = PathBuf::from("/");
    for component in parent_path.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        let next = loop {
            match open_directory_at(&directory, name) {
                Ok(next) => break next,
                Err(error) if error.kind() == ErrorKind::NotFound && create_parents => {
                    match create_directory_at(&directory, name, 0o755) {
                        Ok(()) => sync(&directory, &directory_path)?,
                        Err(create_error) if create_error.kind() == ErrorKind::AlreadyExists => {}
                        Err(create_error) => {
                            return Err(create_error).with_context(|| {
                                format!(
                                    "creating restore target parent {}",
                                    directory_path.join(component.as_os_str()).display()
                                )
                            })
                        }
                    }
                }
                Err(error)
                    if matches!(
                        error.raw_os_error(),
                        Some(libc::ELOOP) | Some(libc::ENOTDIR)
                    ) =>
                {
                    bail!(
                        "restore target {} contains symlink or non-directory ancestry at {}",
                        path.display(),
                        directory_path.join(component.as_os_str()).display()
                    )
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "opening restore target parent {}",
                            directory_path.join(component.as_os_str()).display()
                        )
                    })
                }
            }
        };
        directory = next;
        directory_path.push(name);
    }
    Ok(RestoreTarget {
        display_path,
        parent_path,
        parent: directory,
    })
}

#[cfg(target_os = "linux")]
fn prepare_restore_target(path: &Path, create_parents: bool) -> Result<RestoreTarget> {
    prepare_restore_target_with_sync(path, create_parents, &mut |directory, path| {
        sync_directory(directory, path, "restore")
    })
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn create_restore_target_parent_with_sync<F>(path: &Path, mut sync: F) -> Result<()>
where
    F: FnMut(&Path) -> Result<()>,
{
    prepare_restore_target_with_sync(path, true, &mut |_, parent| sync(parent)).map(|_| ())
}

#[cfg(target_os = "linux")]
fn open_restore_target(target: &RestoreTarget, directory: bool) -> Result<Option<File>> {
    let file = match open_entry_at(&target.parent, target.name(), directory) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            bail!(
                "restore target {} must not be a symlink",
                target.display_path.display()
            )
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!("opening restore target {}", target.display_path.display())
            })
        }
    };
    let metadata = file.metadata()?;
    if (directory && !metadata.is_dir()) || (!directory && !metadata.is_file()) {
        bail!(
            "restore target {} has the wrong file type",
            target.display_path.display()
        )
    }
    Ok(Some(file))
}

#[cfg(target_os = "linux")]
fn target_entry_matches(target: &RestoreTarget, opened: &File) -> Result<bool> {
    let name = component_name(target.name(), "restore target name")?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe {
        libc::fstatat(
            target.parent.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        let error = std::io::Error::last_os_error();
        if error.kind() == ErrorKind::NotFound {
            return Ok(false);
        }
        return Err(error).with_context(|| {
            format!(
                "checking restore target identity {}",
                target.display_path.display()
            )
        });
    }
    let stat = unsafe { stat.assume_init() };
    let metadata = opened.metadata()?;
    Ok(stat.st_dev == metadata.dev()
        && stat.st_ino == metadata.ino()
        && (!metadata.is_file()
            || (stat.st_ctime == metadata.ctime() && stat.st_ctime_nsec == metadata.ctime_nsec())))
}
#[cfg(target_os = "linux")]
fn ensure_target_parent_current(target: &RestoreTarget) -> Result<()> {
    let current = prepare_restore_target(&target.display_path, false)?;
    if file_identity(&current.parent.metadata()?) != file_identity(&target.parent.metadata()?) {
        bail!(
            "restore target parent {} changed during restore",
            target.parent_path.display()
        )
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn validate_existing_database(
    target: &RestoreTarget,
    manifest: &BackupManifest,
) -> Result<Option<File>> {
    let Some(file) = open_restore_target(target, false)? else {
        return Ok(None);
    };
    validate_database_against_manifest(&sqlite_fd_path(&file), Some(&file), manifest)
        .context("existing restore database does not match backup")?;
    if !target_entry_matches(target, &file)? {
        bail!(
            "restore database target {} changed during validation",
            target.display_path.display()
        )
    }
    Ok(Some(file))
}

#[cfg(target_os = "linux")]
fn validate_existing_artifacts(
    target: &RestoreTarget,
    manifest: &BackupManifest,
) -> Result<Option<File>> {
    let Some(directory) = open_restore_target(target, true)? else {
        return Ok(None);
    };
    validate_open_artifacts_against_manifest(&directory, &target.display_path, manifest)
        .context("existing restore artifacts do not match backup")?;
    if !target_entry_matches(target, &directory)? {
        bail!(
            "restore artifact target {} changed during validation",
            target.display_path.display()
        )
    }
    Ok(Some(directory))
}

#[cfg(target_os = "linux")]
fn validate_complete_targets(
    db_target: &RestoreTarget,
    artifacts_target: &RestoreTarget,
    manifest: &BackupManifest,
) -> Result<(File, File)> {
    let database = validate_existing_database(db_target, manifest)?
        .context("restored database target is missing")?;
    let artifacts = validate_existing_artifacts(artifacts_target, manifest)?
        .context("restored artifact target is missing")?;
    ensure_target_parent_current(db_target)?;
    ensure_target_parent_current(artifacts_target)?;
    Ok((database, artifacts))
}

#[cfg(target_os = "linux")]
fn final_restore_report(
    backup: &Path,
    db_target: &RestoreTarget,
    artifacts_target: &RestoreTarget,
    manifest: &BackupManifest,
) -> Result<RestoreReport> {
    ensure_target_parent_current(db_target)?;
    ensure_target_parent_current(artifacts_target)?;
    let database =
        open_restore_target(db_target, false)?.context("restored database target is missing")?;
    let database_path = sqlite_fd_path(&database);
    let mut connection =
        Connection::open_with_flags(&database_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .context("reopening restored database through no-follow descriptor")?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Exclusive)
        .context("locking restored database for final validation")?;
    db_target.validate_no_effective_sqlite_sidecars()?;
    validate_open_database_against_manifest(&database_path, &database, &transaction, manifest)
        .context("restored database does not match backup manifest")?;
    if !target_entry_matches(db_target, &database)? {
        bail!(
            "restore database target {} changed during final validation",
            db_target.display_path.display()
        )
    }
    restore_report(
        backup,
        &db_target.display_path,
        &artifacts_target.display_path,
        &transaction,
        manifest,
    )
}

#[cfg(target_os = "linux")]
struct RestoreInstall<'a> {
    db_stage: &'a File,
    db_name: &'a OsStr,
    artifacts_stage: &'a File,
    artifacts_name: &'a OsStr,
    db_target: &'a RestoreTarget,
    artifacts_target: &'a RestoreTarget,
    selection: (bool, bool),
}

#[cfg(target_os = "linux")]
fn install_staged_restore<F, A>(
    install: RestoreInstall<'_>,
    before_install: F,
    after_artifacts_install: A,
) -> Result<()>
where
    F: FnOnce(),
    A: FnOnce(),
{
    let (install_db, install_artifacts) = install.selection;
    before_install();
    if install_artifacts {
        rename_noreplace_at(
            install.artifacts_stage,
            install.artifacts_name,
            &install.artifacts_target.parent,
            install.artifacts_target.name(),
        )
        .context("installing restored artifact tree")?;
        sync_directory(
            &install.artifacts_target.parent,
            &install.artifacts_target.parent_path,
            "restore",
        )?;
        after_artifacts_install();
    }
    if install_db {
        link_at(
            install.db_stage,
            install.db_name,
            &install.db_target.parent,
            install.db_target.name(),
        )
        .context("installing restored database")?;
        sync_directory(
            &install.db_target.parent,
            &install.db_target.parent_path,
            "restore",
        )?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn remove_owned_entry(
    parent: &File,
    parent_path: &Path,
    name: &OsStr,
    identity: FileIdentity,
    directory: bool,
) {
    let Ok(entry) = open_entry_at(parent, name, directory) else {
        return;
    };
    let Ok(metadata) = entry.metadata() else {
        return;
    };
    if file_identity(&metadata) != identity {
        return;
    }
    drop(entry);
    if remove_at(parent, name, directory).is_ok() {
        let _ = sync_directory(parent, parent_path, "restore");
    }
}

#[cfg(target_os = "linux")]
struct OwnedStage {
    path: PathBuf,
    parent_path: PathBuf,
    parent: File,
    name: OsString,
    directory: File,
    identity: FileIdentity,
}

#[cfg(all(test, target_os = "linux"))]
fn open_owned_stage(path: &Path) -> Result<OwnedStage> {
    let target = prepare_restore_target(path, false)?;
    let directory =
        open_restore_target(&target, true)?.context("restore staging directory is missing")?;
    let identity = file_identity(&directory.metadata()?);
    let name = target.name().to_os_string();
    Ok(OwnedStage {
        path: target.display_path,
        parent_path: target.parent_path,
        parent: target.parent,
        name,
        directory,
        identity,
    })
}

#[cfg(target_os = "linux")]
fn cleanup_restore_stages(
    db_stage: &OwnedStage,
    staged_db_name: &OsStr,
    staged_db_identity: FileIdentity,
    artifacts_stage: &OwnedStage,
    staged_artifacts_name: &OsStr,
    staged_artifacts_identity: FileIdentity,
) {
    remove_owned_entry(
        &db_stage.directory,
        &db_stage.path,
        staged_db_name,
        staged_db_identity,
        false,
    );
    remove_owned_entry(
        &artifacts_stage.directory,
        &artifacts_stage.path,
        staged_artifacts_name,
        staged_artifacts_identity,
        true,
    );
    remove_owned_entry(
        &db_stage.parent,
        &db_stage.parent_path,
        &db_stage.name,
        db_stage.identity,
        true,
    );
    if artifacts_stage.path != db_stage.path {
        remove_owned_entry(
            &artifacts_stage.parent,
            &artifacts_stage.parent_path,
            &artifacts_stage.name,
            artifacts_stage.identity,
            true,
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
fn install_restore_targets_selected_inner<F, A>(
    staged_db: &Path,
    staged_artifacts: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    selection: (bool, bool),
    before_install: F,
    after_artifacts_install: A,
) -> Result<()>
where
    F: FnOnce(),
    A: FnOnce(),
{
    let db_stage_path = staged_db
        .parent()
        .context("staged restore database has no parent")?;
    let artifacts_stage_path = staged_artifacts
        .parent()
        .context("staged restore artifacts have no parent")?;
    let db_stage = open_owned_stage(db_stage_path)?;
    let artifacts_stage = open_owned_stage(artifacts_stage_path)?;
    let staged_db_target = prepare_restore_target(staged_db, false)?;
    let staged_artifacts_target = prepare_restore_target(staged_artifacts, false)?;
    let staged_db_file = open_restore_target(&staged_db_target, false)?
        .context("staged restore database is missing")?;
    let staged_artifacts_directory = open_restore_target(&staged_artifacts_target, true)?
        .context("staged restore artifacts are missing")?;
    let staged_db_identity = file_identity(&staged_db_file.metadata()?);
    let staged_artifacts_identity = file_identity(&staged_artifacts_directory.metadata()?);
    let db_target = prepare_restore_target(db_path, true)?;
    let artifacts_target = prepare_restore_target(artifacts_root, true)?;
    let result = install_staged_restore(
        RestoreInstall {
            db_stage: &db_stage.directory,
            db_name: staged_db_target.name(),
            artifacts_stage: &artifacts_stage.directory,
            artifacts_name: staged_artifacts_target.name(),
            db_target: &db_target,
            artifacts_target: &artifacts_target,
            selection,
        },
        before_install,
        after_artifacts_install,
    );
    cleanup_restore_stages(
        &db_stage,
        staged_db
            .file_name()
            .expect("staged database has a file name"),
        staged_db_identity,
        &artifacts_stage,
        staged_artifacts
            .file_name()
            .expect("staged artifacts have a file name"),
        staged_artifacts_identity,
    );
    result
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn install_restore_targets_selected_with_hooks<F, A>(
    staged_db: &Path,
    staged_artifacts: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    selection: (bool, bool),
    before_install: F,
    after_artifacts_install: A,
) -> Result<()>
where
    F: FnOnce(),
    A: FnOnce(),
{
    install_restore_targets_selected_inner(
        staged_db,
        staged_artifacts,
        db_path,
        artifacts_root,
        selection,
        before_install,
        after_artifacts_install,
    )
}

#[cfg(target_os = "linux")]
fn create_owned_stage(
    parent: &File,
    parent_path: &Path,
    path: &Path,
) -> Result<Option<OwnedStage>> {
    let name = path
        .file_name()
        .context("restore staging path has no file name")?;
    match create_directory_at(parent, name, 0o755) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            match open_directory_at(parent, name) {
                Ok(_) => return Ok(None),
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                Err(error)
                    if matches!(
                        error.raw_os_error(),
                        Some(libc::ELOOP) | Some(libc::ENOTDIR)
                    ) =>
                {
                    bail!(
                        "restore staging path {} must not be a symlink or non-directory",
                        path.display()
                    )
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("opening restore staging {}", path.display()))
                }
            }
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("creating restore staging {}", path.display()))
        }
    }
    sync_directory(parent, parent_path, "restore")?;
    let directory = open_directory_at(parent, name)
        .with_context(|| format!("opening restore staging {}", path.display()))?;
    let identity = file_identity(&directory.metadata()?);
    Ok(Some(OwnedStage {
        path: path.to_path_buf(),
        parent_path: parent_path.to_path_buf(),
        parent: parent.try_clone()?,
        name: name.to_os_string(),
        directory,
        identity,
    }))
}

#[cfg(target_os = "linux")]
fn allocate_restore_stage_dirs<F: FnMut(&Path, &Path)>(
    db_parent: &File,
    db_parent_path: &Path,
    artifacts_parent: &File,
    artifacts_parent_path: &Path,
    before_create: &mut F,
) -> Result<(OwnedStage, OwnedStage)> {
    loop {
        let (db_stage_path, artifacts_stage_path) =
            restore_stage_paths(db_parent_path, artifacts_parent_path);
        before_create(&db_stage_path, &artifacts_stage_path);
        let Some(db_stage) = create_owned_stage(db_parent, db_parent_path, &db_stage_path)? else {
            continue;
        };
        match create_owned_stage(
            artifacts_parent,
            artifacts_parent_path,
            &artifacts_stage_path,
        ) {
            Ok(Some(artifacts_stage)) => return Ok((db_stage, artifacts_stage)),
            Ok(None) => {
                remove_owned_entry(
                    &db_stage.parent,
                    &db_stage.parent_path,
                    &db_stage.name,
                    db_stage.identity,
                    true,
                );
            }
            Err(error) => {
                remove_owned_entry(
                    &db_stage.parent,
                    &db_stage.parent_path,
                    &db_stage.name,
                    db_stage.identity,
                    true,
                );
                return Err(error);
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn restore_stage_paths(db_parent: &Path, artifacts_parent: &Path) -> (PathBuf, PathBuf) {
    let nonce = CAS_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    (
        db_parent.join(format!(
            ".restore-db-staging-{}-{nonce}",
            std::process::id()
        )),
        artifacts_parent.join(format!(
            ".restore-artifacts-staging-{}-{nonce}",
            std::process::id()
        )),
    )
}

#[cfg(target_os = "linux")]
fn restore_inner<S, C, I, A, V>(
    backup: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    hooks: (S, C, I, A, V),
) -> Result<RestoreReport>
where
    S: FnMut(&Path, &Path),
    C: FnOnce(&Path),
    I: FnOnce(),
    A: FnOnce(),
    V: FnOnce(),
{
    let (
        mut before_stage_create,
        after_database_copy,
        before_install,
        after_artifacts_install,
        before_final_validation,
    ) = hooks;
    crate::run_store::validate_db_write_path(db_path)?;
    let db_display = absolute_target_path(db_path)?;
    let artifacts_display = absolute_target_path(artifacts_root)?;
    if db_display == artifacts_display
        || db_display.starts_with(&artifacts_display)
        || artifacts_display.starts_with(&db_display)
    {
        bail!(
            "restore database and artifact targets overlap: {} and {}",
            db_path.display(),
            artifacts_root.display()
        )
    }
    let (manifest, backup_db) = load_backup(backup)?;
    validate_database_against_manifest(&backup_db, None, &manifest)?;
    validate_artifacts_against_manifest(&backup.join("artifacts"), &manifest)?;

    let db_target = prepare_restore_target(&db_display, true)?;
    db_target.validate_no_sqlite_sidecars()?;
    let artifacts_target = prepare_restore_target(&artifacts_display, true)?;
    let existing_db = validate_existing_database(&db_target, &manifest)?;
    let existing_artifacts = validate_existing_artifacts(&artifacts_target, &manifest)?;
    if let (Some(_), Some(_)) = (&existing_db, &existing_artifacts) {
        return final_restore_report(backup, &db_target, &artifacts_target, &manifest);
    }

    let (db_stage, artifacts_stage) = allocate_restore_stage_dirs(
        &db_target.parent,
        &db_target.parent_path,
        &artifacts_target.parent,
        &artifacts_target.parent_path,
        &mut before_stage_create,
    )?;
    let staged_artifacts_name = OsStr::new("artifacts");
    let staged_artifacts = artifacts_stage.path.join(staged_artifacts_name);
    create_directory_at(&artifacts_stage.directory, staged_artifacts_name, 0o755)
        .context("creating staged restore artifact root")?;
    sync_directory(&artifacts_stage.directory, &artifacts_stage.path, "restore")?;
    let staged_artifacts_directory =
        open_directory_at(&artifacts_stage.directory, staged_artifacts_name)
            .context("opening staged restore artifact root")?;
    let staged_artifacts_identity = file_identity(&staged_artifacts_directory.metadata()?);

    let staged_db_name = OsStr::new("ledger.sqlite");
    let staged_db = db_stage.path.join(staged_db_name);
    let mut input =
        open_file_no_follow(&backup_db).context("opening backup database for restore")?;
    let mut output = create_file_at(&db_stage.directory, staged_db_name)
        .context("creating staged restore database")?;
    std::io::copy(&mut input, &mut output)?;
    output.flush()?;
    output.sync_all()?;
    drop(output);
    sync_directory(&db_stage.directory, &db_stage.path, "restore")?;
    after_database_copy(&staged_db);
    let staged_db_file = open_entry_at(&db_stage.directory, staged_db_name, false)
        .context("opening staged restore database")?;
    let staged_db_identity = file_identity(&staged_db_file.metadata()?);
    let staged_db_fd_path = sqlite_fd_path(&staged_db_file);
    validate_database_against_manifest(&staged_db_fd_path, Some(&staged_db_file), &manifest)
        .context("staged restore database does not match backup manifest")?;
    for artifact in &manifest.artifacts {
        let hash = normalize_digest(&artifact.sha256, "backup artifact sha256")?;
        let source = cas_path(&backup.join("artifacts"), &hash)?;
        copy_cas_object_to_open_directory(
            &source,
            &staged_artifacts_directory,
            &staged_artifacts,
            Some(&hash),
            Some(artifact.size_bytes),
        )?;
    }
    let staged_report = verify_open_cas(
        &staged_db_fd_path,
        &staged_artifacts_directory,
        &staged_artifacts,
    )?;
    if !staged_report.ok
        || !staged_report.missing_objects.is_empty()
        || !staged_report.corrupt_objects.is_empty()
    {
        bail!(
            "staged restore failed integrity verification: records={:?}, foreign_keys={:?}",
            staged_report.corrupt_records,
            staged_report.foreign_key_violations
        )
    }

    let install_result = install_staged_restore(
        RestoreInstall {
            db_stage: &db_stage.directory,
            db_name: staged_db_name,
            artifacts_stage: &artifacts_stage.directory,
            artifacts_name: staged_artifacts_name,
            db_target: &db_target,
            artifacts_target: &artifacts_target,
            selection: (existing_db.is_none(), existing_artifacts.is_none()),
        },
        before_install,
        after_artifacts_install,
    );
    if install_result.is_ok() {
        before_final_validation();
    }
    cleanup_restore_stages(
        &db_stage,
        staged_db_name,
        staged_db_identity,
        &artifacts_stage,
        staged_artifacts_name,
        staged_artifacts_identity,
    );

    let complete = validate_complete_targets(&db_target, &artifacts_target, &manifest);
    let (database, artifacts) = match (install_result, complete) {
        (_, Ok(targets)) => targets,
        (Err(error), Err(_)) => return Err(error),
        (Ok(()), Err(error)) => return Err(error),
    };
    let final_report = verify_open_cas(
        &sqlite_fd_path(&database),
        &artifacts,
        &artifacts_target.display_path,
    )?;
    if !final_report.ok {
        bail!(
            "restored ledger failed final integrity verification: records={:?}, foreign_keys={:?}",
            final_report.corrupt_records,
            final_report.foreign_key_violations
        )
    }
    final_restore_report(backup, &db_target, &artifacts_target, &manifest)
}

/// Restore a verified backup into absent targets, or complete a matching partial install.
#[cfg(target_os = "linux")]
pub(crate) fn restore(
    backup: &Path,
    db_path: &Path,
    artifacts_root: &Path,
) -> Result<RestoreReport> {
    restore_inner(
        backup,
        db_path,
        artifacts_root,
        (|_, _| {}, |_| {}, || {}, || {}, || {}),
    )
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn restore(
    _backup: &Path,
    _db_path: &Path,
    _artifacts_root: &Path,
) -> Result<RestoreReport> {
    bail!("ledger restore is supported only on Linux")
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn restore_with_install_hook<S, C, I, A, V>(
    backup: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    hooks: (S, C, I, A, V),
) -> Result<RestoreReport>
where
    S: FnMut(&Path, &Path),
    C: FnOnce(&Path),
    I: FnOnce(),
    A: FnOnce(),
    V: FnOnce(),
{
    restore_inner(backup, db_path, artifacts_root, hooks)
}

#[cfg(test)]
mod tests;
