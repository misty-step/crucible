//! Durable, normalized eval-attempt ledger layered on the existing run-store database.
//!
//! This facade preserves the stable `run_store::ledger` surface while child
//! modules own the storage implementation.

use std::sync::atomic::AtomicU64;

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

#[allow(unused_imports)]
pub use maintenance::{BackupReport, RestoreReport};
#[allow(unused_imports)]
pub use model::{
    ArtifactPath, ArtifactReference, AttemptDetail, AttemptEvent, AttemptIdentity,
    AttemptImportManifest, AttemptList, AttemptListFilter, AttemptRegistration, AttemptSummary,
    FinalizedAttempt, ImportReport, ManifestArtifact, ManifestAttempt, ManifestDefinition,
    ManifestTreatment, MissingArtifact, NormalizedDefinition, RegisteredAttempt,
    RequestedTreatment, ScoreFields, TerminalOutcome, UsageFields, VerifyReport,
};

pub(crate) use artifacts::{artifacts_root, stage_artifacts};
pub(crate) use attempts::{
    finalize_attempt, finalize_attempt_with, import_terminal_attempt, register_attempt,
};
pub(crate) use import::import_manifest;
pub(crate) use maintenance::{backup, reconcile_stale_attempts, restore, verify};
pub(crate) use model::init_schema;
pub(crate) use query::{
    list_attempts, query_artifact_references, resolve_artifact_uri, show_attempt,
};
