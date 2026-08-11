use super::*;
#[cfg(target_os = "macos")]
use crate::unix_fs::{c_string, metadata_at_no_follow, open_directory_at, remove_at};

pub(super) fn build_command(
    request: &RunnerExchangeRequest,
    executable: &Path,
    args: &[String],
    workspace: &Path,
    executable_root: &Path,
) -> Result<Command> {
    let mut command = sandbox_command(
        request.authority.network,
        executable,
        args,
        workspace,
        executable_root,
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let cpu_budget_ms = u64::from(request.limits.cpu_millicores)
            .saturating_mul(request.limits.timeout_ms)
            / 1_000;
        let cpu_seconds = cpu_budget_ms
            .saturating_add(999)
            .saturating_div(1_000)
            .max(1);
        let file_limit_bytes = storage_limit_bytes(request.limits.storage_mb)?;
        // SAFETY: The post-fork closure calls only fork-safe syscalls, passes initialized
        // stack `rlimit` pointers, uses current-process IDs, and transfers no ownership.
        unsafe {
            command.pre_exec(move || {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let cpu_limit = libc::rlimit {
                    rlim_cur: cpu_seconds,
                    rlim_max: cpu_seconds,
                };
                if libc::setrlimit(libc::RLIMIT_CPU, &cpu_limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let file_limit = libc::rlimit {
                    rlim_cur: file_limit_bytes,
                    rlim_max: file_limit_bytes,
                };
                if libc::setrlimit(libc::RLIMIT_FSIZE, &file_limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    Ok(command)
}
#[cfg(target_os = "macos")]
fn sandbox_command(
    network: NetworkAuthority,
    executable: &Path,
    args: &[String],
    workspace: &Path,
    executable_root: &Path,
) -> Result<Command> {
    let sandbox = sandbox_executable()
        .context("the local process driver has no enforcing sandbox backend")?;
    let mut command = Command::new(sandbox);
    command
        .args([
            "-p",
            sandbox_profile(workspace, executable_root, network).as_str(),
            "--",
        ])
        .arg(executable)
        .args(args);
    Ok(command)
}

#[cfg(target_os = "linux")]
fn sandbox_command(
    network: NetworkAuthority,
    executable: &Path,
    args: &[String],
    workspace: &Path,
    executable_root: &Path,
) -> Result<Command> {
    if network != NetworkAuthority::Deny {
        bail!("the Linux process driver supports only denied network authority");
    }
    let sandbox = sandbox_executable()
        .context("the local process driver has no enforcing sandbox backend")?;
    let mut command = Command::new(sandbox);
    command.args(["--die-with-parent", "--unshare-all"]);
    for runtime_root in ["/usr", "/bin", "/sbin", "/lib", "/lib64"] {
        if Path::new(runtime_root).exists() {
            command.args(["--ro-bind", runtime_root, runtime_root]);
        }
    }
    command
        .arg("--ro-bind")
        .arg(executable_root)
        .arg(executable_root);
    command
        .args(["--proc", "/proc", "--dev", "/dev", "--bind"])
        .arg(workspace)
        .arg(workspace)
        .arg("--chdir")
        .arg(workspace)
        .arg("--")
        .arg(executable)
        .args(args);
    Ok(command)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn sandbox_command(
    _network: NetworkAuthority,
    _executable: &Path,
    _args: &[String],
    _workspace: &Path,
    _executable_root: &Path,
) -> Result<Command> {
    bail!("the local process driver has no enforcing sandbox backend")
}

#[cfg(target_os = "macos")]
fn sandbox_executable() -> Option<&'static Path> {
    let path = Path::new("/usr/bin/sandbox-exec");
    path.is_file().then_some(path)
}

#[cfg(target_os = "linux")]
fn sandbox_executable() -> Option<&'static Path> {
    [Path::new("/usr/bin/bwrap"), Path::new("/bin/bwrap")]
        .into_iter()
        .find(|path| path.is_file())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn sandbox_executable() -> Option<&'static Path> {
    None
}

pub(super) fn sandbox_available() -> bool {
    sandbox_executable().is_some()
}
#[cfg(any(target_os = "macos", test))]
pub(super) fn sandbox_profile(
    workspace: &Path,
    executable_root: &Path,
    network: NetworkAuthority,
) -> String {
    let workspace = sandbox_path(workspace);
    let executable_root = sandbox_path(executable_root);
    let mut profile = format!(
        "(version 1)\n(import \"system.sb\")\n(allow process*)\n(allow process-exec (subpath \"/bin\"))\n(allow process-exec (subpath \"/usr/bin\"))\n(allow process-exec (subpath \"/usr/sbin\"))\n(allow process-exec (subpath \"{executable_root}\"))\n(allow file-read* (subpath \"{executable_root}\"))\n(allow file-read* (subpath \"{workspace}\"))\n(allow file-write* (subpath \"{workspace}\"))\n(allow file-read* (subpath \"/private/var/select\"))\n(allow file-read* (subpath \"/bin\"))\n(allow file-read* (subpath \"/usr/bin\"))\n(deny file-read* (subpath \"/Users\"))\n(deny file-read* (subpath \"/private/etc\"))\n(deny file-read* (subpath \"/private/var/root\"))\n(deny file-read* (subpath \"/private/var/db\"))\n(deny file-read* (subpath \"/Volumes\"))\n",
    );
    // The broad user-home denial above also matches a workspace under /Users.
    // Regrant only the declared workspace after the denial so normal checkouts
    // remain executable without exposing sibling credential trees.
    profile.push_str(&format!(
        "(allow file-read* (subpath \"{workspace}\"))\n(allow file-write* (subpath \"{workspace}\"))\n"
    ));
    // A child that can fork and call setsid can escape process-group cleanup.
    // Local adapters are therefore single-process executables.
    profile.push_str("(deny process-fork)\n");
    if network == NetworkAuthority::Deny {
        profile.push_str("(deny network*)\n");
    }
    if network == NetworkAuthority::Anonymous {
        profile.push_str("(allow network-outbound)\n");
    }
    profile
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn sandbox_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

pub(super) struct InvocationArtifacts {
    #[cfg(not(target_os = "macos"))]
    pub(super) root: PathBuf,
    keep: bool,
    #[cfg(target_os = "macos")]
    parent: std::fs::File,
    #[cfg(target_os = "macos")]
    name: CString,
    #[cfg(target_os = "macos")]
    parent_mode: u32,
}

impl InvocationArtifacts {
    pub(super) fn new(root: &Path) -> std::io::Result<Self> {
        #[cfg(target_os = "macos")]
        let (parent, name, parent_mode) = open_cleanup_root(root)?;
        Ok(Self {
            #[cfg(not(target_os = "macos"))]
            root: root.to_path_buf(),
            keep: false,
            #[cfg(target_os = "macos")]
            parent,
            #[cfg(target_os = "macos")]
            name,
            #[cfg(target_os = "macos")]
            parent_mode,
        })
    }

    pub(super) fn keep(&mut self) {
        self.keep = true;
    }
}

impl Drop for InvocationArtifacts {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        #[cfg(target_os = "macos")]
        {
            let _ = self
                .parent
                .set_permissions(std::fs::Permissions::from_mode(0o700));
            let _ = cleanup_entry_at(&self.parent, &self.name);
            let _ = self
                .parent
                .set_permissions(std::fs::Permissions::from_mode(self.parent_mode));
        }
        #[cfg(not(target_os = "macos"))]
        cleanup_invocation_artifacts(&self.root);
    }
}

#[cfg(target_os = "macos")]
fn open_cleanup_root(root: &Path) -> std::io::Result<(std::fs::File, CString, u32)> {
    let parent = root.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cleanup root has no parent",
        )
    })?;
    let name = root.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "cleanup root has no name")
    })?;
    let parent_path = c_string(parent.as_os_str()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cleanup parent contains NUL",
        )
    })?;
    let name = c_string(name).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cleanup name contains NUL",
        )
    })?;
    // SAFETY: `parent_path` is a live NUL-terminated pointer for this call, `open`
    // retains no pointer, and a successful result is a fresh owned descriptor.
    let fd = unsafe {
        libc::open(
            parent_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh nonnegative descriptor whose ownership transfers here once.
    let parent = unsafe { std::fs::File::from_raw_fd(fd) };
    let parent_mode = parent.metadata()?.permissions().mode() & 0o777;
    Ok((parent, name, parent_mode))
}

#[cfg(target_os = "macos")]
pub(super) fn cleanup_invocation_artifacts(root: &Path) {
    let Ok((parent, name, parent_mode)) = open_cleanup_root(root) else {
        return;
    };
    let _ = parent.set_permissions(std::fs::Permissions::from_mode(0o700));
    let _ = cleanup_entry_at(&parent, &name);
    let _ = parent.set_permissions(std::fs::Permissions::from_mode(parent_mode));
}

#[cfg(target_os = "macos")]
fn cleanup_entry_at(parent: &std::fs::File, name: &CStr) -> std::io::Result<()> {
    // The process group is fully reaped before this cleanup runs, so no runner
    // can replace an entry between classification and permission repair. All
    // traversal and deletion after repair stays relative to held directory files.
    let name_os = std::ffi::OsStr::from_bytes(name.to_bytes());
    let metadata = match metadata_at_no_follow(parent, name_os) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return remove_at(parent, name_os, false);
    }
    const AT_SYMLINK_NOFOLLOW_ANY: libc::c_int = 0x0800;
    // SAFETY: `parent` owns a valid descriptor, `name` is a live NUL-terminated pointer,
    // and `fchmodat` retains neither the pointer nor descriptor ownership.
    if unsafe {
        libc::fchmodat(
            parent.as_raw_fd(),
            name.as_ptr(),
            0o700,
            AT_SYMLINK_NOFOLLOW_ANY,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }

    let directory = match open_directory_at(parent, name_os) {
        Ok(directory) => directory,
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::ELOOP) | Some(libc::ENOTDIR)
            ) =>
        {
            return remove_at(parent, name_os, false);
        }
        Err(error) => return Err(error),
    };
    // SAFETY: `directory` owns a valid descriptor, and `dup` creates an independently
    // owned descriptor without consuming the original.
    let iterator_fd = unsafe { libc::dup(directory.as_raw_fd()) };
    if iterator_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `iterator_fd` is a valid owned duplicate; success transfers its ownership
    // to `stream`, while failure leaves ownership here for the explicit `close`.
    let stream = unsafe { libc::fdopendir(iterator_fd) };
    if stream.is_null() {
        // SAFETY: `fdopendir` failed, so `iterator_fd` remains owned and is closed once.
        unsafe {
            libc::close(iterator_fd);
        }
        return Err(std::io::Error::last_os_error());
    }

    let mut first_error = None;
    loop {
        // SAFETY: `stream` is open and exclusively used by this loop; `readdir`
        // retains ownership and returns storage owned by the stream.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            break;
        }
        // SAFETY: A nonnull `readdir` result contains an inline NUL-terminated `d_name`;
        // this borrow ends before the next `readdir` call or `closedir`.
        let child = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if child.to_bytes() == b"." || child.to_bytes() == b".." {
            continue;
        }
        if let Err(error) = cleanup_entry_at(&directory, child) {
            first_error.get_or_insert(error);
        }
    }
    // SAFETY: `stream` remains open and owned here; `closedir` consumes it and closes
    // its transferred duplicate descriptor exactly once.
    unsafe {
        libc::closedir(stream);
    }
    drop(directory);
    if let Err(error) = remove_at(parent, name_os, true) {
        first_error.get_or_insert(error);
    }
    first_error.map_or(Ok(()), Err)
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn cleanup_invocation_artifacts(root: &Path) {
    let Ok(metadata) = std::fs::symlink_metadata(root) else {
        return;
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        let _ = std::fs::remove_file(root);
        return;
    }
    if std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).is_err() {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            cleanup_invocation_artifacts(&entry.path());
        }
    }
    let _ = std::fs::remove_dir(root);
}

#[cfg(not(unix))]
pub(super) fn cleanup_invocation_artifacts(root: &Path) {
    let _ = std::fs::remove_dir_all(root);
}

pub(super) struct IsolatedEnvironment {
    pub(super) home: PathBuf,
    pub(super) config: PathBuf,
    pub(super) data: PathBuf,
    pub(super) cache: PathBuf,
    pub(super) state: PathBuf,
    pub(super) tmp: PathBuf,
}

pub(super) fn prepare_isolated_environment(workspace: &Path) -> Result<IsolatedEnvironment> {
    let root = workspace.join(ISOLATION_DIR);
    ensure_no_symlink_path(&root, workspace)?;
    let mut cleanup = InvocationArtifacts::new(&root)?;
    let environment = IsolatedEnvironment {
        home: root.join("home"),
        config: root.join("config"),
        data: root.join("data"),
        cache: root.join("cache"),
        state: root.join("state"),
        tmp: root.join("tmp"),
    };
    for directory in [
        &environment.home,
        &environment.config,
        &environment.data,
        &environment.cache,
        &environment.state,
        &environment.tmp,
    ] {
        ensure_no_symlink_path(directory, workspace)?;
        std::fs::create_dir_all(directory).with_context(|| {
            format!("creating isolated runner directory {}", directory.display())
        })?;
    }
    cleanup.keep();
    Ok(environment)
}

pub(super) struct ExecutableSnapshot {
    pub(super) path: PathBuf,
    pub(super) directory: DriverTempDir,
}

pub(super) struct DriverTempDir(pub(super) PathBuf);

impl Drop for DriverTempDir {
    fn drop(&mut self) {
        cleanup_invocation_artifacts(&self.0);
    }
}

pub(super) fn snapshot_executable(
    source: &Path,
    declared_digest: &str,
) -> Result<ExecutableSnapshot> {
    let mut source_options = std::fs::OpenOptions::new();
    source_options.read(true);
    #[cfg(unix)]
    source_options.custom_flags(libc::O_NOFOLLOW);
    let mut source_file = source_options
        .open(source)
        .with_context(|| format!("opening configured executable {}", source.display()))?;
    if !source_file.metadata()?.is_file() {
        bail!("configured executable is not a regular file");
    }

    let snapshot_dir = create_driver_temp_dir()?;
    let snapshot = snapshot_dir.0.join("executable");
    let mut snapshot_options = std::fs::OpenOptions::new();
    snapshot_options.write(true).create_new(true);
    #[cfg(unix)]
    {
        snapshot_options.custom_flags(libc::O_NOFOLLOW).mode(0o500);
    }
    let mut snapshot_file = snapshot_options.open(&snapshot)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = source_file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        snapshot_file.write_all(&buffer[..count])?;
    }
    snapshot_file.sync_all()?;
    drop(snapshot_file);
    verify_declared_digest(declared_digest, &format!("{:x}", hasher.finalize()))?;
    verify_declared_digest(declared_digest, &sha256_file(&snapshot)?)?;
    #[cfg(unix)]
    std::fs::set_permissions(&snapshot_dir.0, std::fs::Permissions::from_mode(0o500))?;

    Ok(ExecutableSnapshot {
        path: snapshot,
        directory: snapshot_dir,
    })
}

fn create_driver_temp_dir() -> Result<DriverTempDir> {
    static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir();
    for _ in 0..32 {
        let suffix = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!(
            "crucible-runner-adapter-{}-{suffix}",
            std::process::id()
        ));
        match std::fs::create_dir(&path) {
            Ok(()) => {
                #[cfg(unix)]
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
                return Ok(DriverTempDir(std::fs::canonicalize(path)?));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error).context("creating driver-owned adapter directory"),
        }
    }
    bail!("could not allocate a driver-owned adapter directory")
}

pub(super) fn ensure_no_symlink_path(path: &Path, root: &Path) -> Result<()> {
    let relative = path
        .strip_prefix(root)
        .context("isolation path escapes workspace")?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            bail!("isolation path contains a non-normal component");
        };
        current.push(name);
        if let Ok(metadata) = std::fs::symlink_metadata(&current) {
            if metadata.file_type().is_symlink() {
                bail!("path contains a symlink: {}", current.display());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
