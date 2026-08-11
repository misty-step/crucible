//! Durable, normalized eval-attempt ledger layered on the existing run-store database.
//!
//! This facade preserves the stable `run_store::ledger` surface while child
//! modules own the storage implementation.

#[cfg(unix)]
use std::ffi::{CString, OsStr};
#[cfg(unix)]
use std::fs::File;
use std::fs::Metadata;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(unix)]
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::sync::atomic::AtomicU64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct FileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    kind: u32,
}

pub(super) fn file_identity(metadata: &Metadata) -> FileIdentity {
    #[cfg(unix)]
    {
        FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
            kind: metadata.mode() & libc::S_IFMT,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        FileIdentity {}
    }
}

#[cfg(unix)]
pub(super) fn open_directory_at(parent: &File, name: &OsStr) -> std::io::Result<File> {
    let name = CString::new(name.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

const SCHEMA_VERSION: &str = "crucible.eval_ledger.v1";
const IMPORT_SCHEMA: &str = "crucible.attempt_import.v1";
const BACKUP_SCHEMA: &str = "crucible.eval_ledger_backup.v1";
const CAS_SCHEME: &str = "cas://sha256/";
static CAS_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

mod artifacts;
mod attempts;
mod import;
mod maintenance;
mod model;
mod query;
#[cfg(test)]
mod tests;

pub use model::{
    ArtifactPath, ArtifactReference, AttemptIdentity, AttemptListFilter, AttemptRegistration,
    MissingArtifact, NormalizedDefinition, RegisteredAttempt, RequestedTreatment, ScoreFields,
    TerminalOutcome, UsageFields,
};

pub(crate) use artifacts::{
    artifacts_root, cleanup_created_objects, publish_staged_objects, remove_staged_objects,
    stage_artifacts, CreatedCasObject,
};
pub(crate) use attempts::{
    claim_registered_attempt, finalize_attempt, finalize_attempt_with, import_terminal_attempt,
    register_and_claim_attempt, register_attempt, renew_attempt_execution,
};
pub(crate) use import::import_manifest;
pub(crate) use maintenance::{backup, reconcile_stale_attempts, restore, verify};
pub(crate) use model::{canonical_json, init_schema, is_terminal_status};
pub(crate) use query::{
    list_attempts, query_artifact_references, resolve_artifact_uri, show_attempt,
};
