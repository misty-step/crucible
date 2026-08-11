use std::collections::HashMap;
use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};
use rusqlite::TransactionBehavior;
use serde_json::Value;

use super::artifacts::{
    artifacts_root, cleanup_created_objects, ingest_artifacts, publish_staged_objects,
    remove_staged_objects, CreatedCasObject,
};
use super::attempts::{import_terminal_attempt, ImportDisposition};
use super::model::{
    definition_material, normalize_digest, treatment_material, validate_terminal,
    AttemptImportManifest, AttemptRegistration, ImportReport, NormalizedDefinition,
    RequestedTreatment,
};
use super::IMPORT_SCHEMA;
use crate::run_store::{now_unix_ms, open_initialized, validate_db_write_path};
fn manifest_requested_treatment(requested: &Value) -> RequestedTreatment {
    let string = |name: &str| {
        requested
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    RequestedTreatment {
        model_provider: string("model_provider"),
        model_name: string("model_name"),
        reasoning_effort: string("reasoning_effort"),
        harness_name: string("harness_name"),
        harness_version: string("harness_version"),
        composition: string("composition"),
        requested: requested.clone(),
    }
}

fn resolve_definition(
    reference: &str,
    by_eval: &HashMap<String, NormalizedDefinition>,
    by_digest: &HashMap<String, NormalizedDefinition>,
) -> Result<NormalizedDefinition> {
    if let Some(value) = by_eval.get(reference) {
        return Ok(value.clone());
    }
    let digest = normalize_digest(reference, "definition reference")?;
    by_digest
        .get(&format!("sha256:{digest}"))
        .cloned()
        .with_context(|| format!("unknown definition reference {reference:?}"))
}

fn resolve_treatment(
    reference: &str,
    by_name: &HashMap<String, RequestedTreatment>,
    by_digest: &HashMap<String, RequestedTreatment>,
) -> Result<RequestedTreatment> {
    if let Some(value) = by_name.get(reference) {
        return Ok(value.clone());
    }
    let digest = normalize_digest(reference, "treatment reference")?;
    by_digest
        .get(&format!("sha256:{digest}"))
        .cloned()
        .with_context(|| format!("unknown treatment reference {reference:?}"))
}

/// Import a complete manifest with CAS publication and references in one immediate transaction.
pub(crate) fn import_manifest(
    db_path: &Path,
    manifest_path: &Path,
    source_root: &Path,
) -> Result<ImportReport> {
    validate_db_write_path(db_path)?;
    let manifest_bytes = fs::read(manifest_path)
        .with_context(|| format!("reading manifest {}", manifest_path.display()))?;
    let manifest: AttemptImportManifest = serde_json::from_slice(&manifest_bytes)
        .with_context(|| format!("parsing manifest {}", manifest_path.display()))?;
    if manifest.schema_version != IMPORT_SCHEMA {
        bail!("unsupported manifest schema {:?}", manifest.schema_version)
    }
    let mut definitions_by_eval = HashMap::new();
    let mut definitions_by_digest = HashMap::new();
    for definition in &manifest.definitions {
        let (digest, _) = definition_material(definition)?;
        if let Some(previous) =
            definitions_by_eval.insert(definition.eval_id.clone(), definition.clone())
        {
            if &previous != definition {
                bail!(
                    "definition eval_id {} has conflicting content",
                    definition.eval_id
                )
            }
        }
        if let Some(previous) = definitions_by_digest.insert(digest.clone(), definition.clone()) {
            if &previous != definition {
                bail!("definition digest {digest} has ambiguous content")
            }
        }
    }
    let mut treatments_by_name = HashMap::new();
    let mut treatments_by_digest: HashMap<String, RequestedTreatment> = HashMap::new();
    for item in &manifest.treatments {
        if item.name.trim().is_empty() {
            bail!("treatment name must not be empty")
        }
        let treatment = manifest_requested_treatment(&item.requested);
        let (digest, _) = treatment_material(&treatment)?;
        if let Some(previous) = treatments_by_name.insert(item.name.clone(), treatment.clone()) {
            if treatment_material(&previous)?.0 != digest {
                bail!("treatment name {} has conflicting content", item.name)
            }
        }
        if let Some(previous) = treatments_by_digest.get(&digest) {
            if previous.requested != treatment.requested {
                bail!("treatment digest {digest} has conflicting requested content")
            }
        } else {
            treatments_by_digest.insert(digest, treatment);
        }
    }
    let mut conn = open_initialized(db_path)?;
    let mut created = Vec::<CreatedCasObject>::new();
    let result = (|| -> Result<ImportReport> {
        let mut prepared = Vec::new();
        let mut all_missing = Vec::new();
        let mut artifact_count = 0_usize;
        for attempt in &manifest.attempts {
            all_missing.extend(attempt.outcome.missing_artifacts.iter().cloned());
            let definition = resolve_definition(
                &attempt.definition,
                &definitions_by_eval,
                &definitions_by_digest,
            )?;
            let treatment = resolve_treatment(
                &attempt.treatment,
                &treatments_by_name,
                &treatments_by_digest,
            )?;
            let mut outcome = attempt.outcome.clone();
            outcome.result_envelope = None;
            let artifact_paths = std::mem::take(&mut outcome.artifacts);
            validate_terminal(&outcome)?;

            let (references, missing) = ingest_artifacts(
                source_root,
                &artifacts_root(db_path),
                &artifact_paths,
                &mut created,
            )?;
            artifact_count += references.len();
            all_missing.extend(missing.iter().cloned());
            outcome.artifacts = artifact_paths;
            outcome.missing_artifacts.extend(missing);
            prepared.push((
                AttemptRegistration {
                    identity: attempt.identity.clone(),
                    definition,
                    treatment,
                    request_envelope: None,
                },
                outcome,
                references,
            ));
        }
        publish_staged_objects(&mut created)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("begin manifest import")?;
        let mut imported = 0;
        let mut reused = 0;
        for (registration, outcome, references) in prepared {
            let disposition =
                import_terminal_attempt(&tx, &registration, &outcome, &references, now_unix_ms()?)?;
            match disposition {
                ImportDisposition::Imported => imported += 1,
                ImportDisposition::Reused => reused += 1,
            }
        }
        tx.commit().context("commit manifest import")?;
        remove_staged_objects(&created)?;
        Ok(ImportReport {
            schema_version: IMPORT_SCHEMA,
            db: db_path.display().to_string(),
            manifest: manifest_path.display().to_string(),
            definitions: manifest.definitions.len(),
            treatments: manifest.treatments.len(),
            attempts: manifest.attempts.len(),
            imported,
            reused,
            artifacts: artifact_count,
            missing_artifacts: all_missing,
        })
    })();
    match result {
        Ok(report) => Ok(report),
        Err(error) => {
            if let Err(cleanup_error) = cleanup_created_objects(db_path, &created) {
                return Err(error.context(format!("CAS cleanup failed: {cleanup_error:#}")));
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests;
