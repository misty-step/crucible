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
mod filesystem;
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
pub(super) use attempts::finalize_attempt_with;
pub(crate) use attempts::{
    claim_registered_attempt, finalize_attempt, import_terminal_attempt,
    register_and_claim_attempt, register_attempt, renew_attempt_execution,
};
pub(crate) use import::import_manifest;
pub(crate) use maintenance::{
    backup, reconcile_stale_attempts, recover_crash_orphans, restore, verify,
};
pub(crate) use model::{canonical_json, init_schema, is_terminal_status, FinalizedAttempt};
pub(crate) use query::{
    list_attempts, query_artifact_references, resolve_artifact_uri, show_attempt,
};
