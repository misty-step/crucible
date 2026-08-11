use super::harbor::{observed_harbor_reasoning_effort, prepare_harbor_ingest, HarborIngestOptions};
use super::*;

fn relative_artifact_path(root: &Path, path: &Path, field: &str) -> Result<PathBuf> {
    let root = std::fs::canonicalize(root)
        .with_context(|| format!("canonicalizing Harbor ingest root {}", root.display()))?;
    let path = std::fs::canonicalize(path)
        .with_context(|| format!("resolving Harbor {field} {}", path.display()))?;
    path.strip_prefix(&root)
        .map(Path::to_path_buf)
        .with_context(|| format!("Harbor {field} escapes ingest root"))
}

fn direct_harbor_artifacts(
    root: &Path,
    request_path: &Path,
    result_path: &Path,
    trial_path: &Path,
    grader_path: Option<&Path>,
    result: &RunnerExchangeResult,
    receipt: &CanonicalTaskReceipt,
) -> Result<Vec<crate::run_store::ledger::ArtifactPath>> {
    use crate::run_store::ledger::ArtifactPath;

    let mut artifacts = vec![
        ArtifactPath {
            kind: "runner_exchange_request".to_string(),
            path: relative_artifact_path(root, request_path, "request")?,
            expected_sha256: None,
            media_type: Some("application/json".to_string()),
            required: true,
        },
        ArtifactPath {
            kind: "runner_exchange_result".to_string(),
            path: relative_artifact_path(root, result_path, "result")?,
            expected_sha256: None,
            media_type: Some("application/json".to_string()),
            required: true,
        },
        ArtifactPath {
            kind: "harbor_trial".to_string(),
            path: relative_artifact_path(root, trial_path, "trial")?,
            expected_sha256: None,
            media_type: Some("application/json".to_string()),
            required: true,
        },
    ];
    if let Some(path) = grader_path {
        artifacts.push(ArtifactPath {
            kind: "harbor_grader".to_string(),
            path: relative_artifact_path(root, path, "grader")?,
            expected_sha256: None,
            media_type: Some("application/json".to_string()),
            required: true,
        });
    }
    if let Some(reference) = receipt.failure_detail_ref.as_deref() {
        let (sha256, relative) = reference
            .strip_prefix("sha256:")
            .and_then(|value| value.split_once('@'))
            .context("Harbor failure_detail_ref is malformed")?;
        artifacts.push(ArtifactPath {
            kind: "failure_detail".to_string(),
            path: PathBuf::from(relative),
            expected_sha256: Some(sha256.to_string()),
            media_type: None,
            required: true,
        });
    }
    if let Some(reference) = receipt.transcript_ref.as_deref() {
        let (sha256, relative) = reference
            .strip_prefix("sha256:")
            .and_then(|value| value.split_once('@'))
            .context("Harbor transcript_ref is malformed")?;
        let already_staged = result.evidence.iter().any(|evidence| {
            evidence.kind == "transcript" && evidence.sha256 == sha256 && evidence.path == relative
        });
        if !already_staged {
            artifacts.push(ArtifactPath {
                kind: "transcript".to_string(),
                path: PathBuf::from(relative),
                expected_sha256: Some(sha256.to_string()),
                media_type: None,
                required: true,
            });
        }
    }
    for evidence in &result.evidence {
        artifacts.push(ArtifactPath {
            kind: evidence.kind.clone(),
            path: PathBuf::from(&evidence.path),
            expected_sha256: Some(evidence.sha256.clone()),
            media_type: Some(evidence.media_type.clone()),
            required: true,
        });
    }
    Ok(artifacts)
}

fn direct_harbor_registration(
    request: &RunnerExchangeRequest,
    receipt: &CanonicalTaskReceipt,
    trial: &Value,
) -> Result<crate::run_store::ledger::AttemptRegistration> {
    use crate::run_store::ledger::{
        AttemptIdentity, AttemptRegistration, NormalizedDefinition, RequestedTreatment,
    };

    let definition = NormalizedDefinition {
        eval_id: format!(
            "direct_harbor:{}:{}",
            receipt.crucible_run_id, receipt.task_id
        ),
        schema_version: Some(receipt.schema_version.clone()),
        definition: json!({
            "request": serde_json::to_value(request)?,
            "trial": trial,
        }),
        source_repo: Some(request.provenance.repo.clone()),
        source_revision: Some(request.provenance.git_sha.clone()),
    };
    let model = request.candidate.model.as_ref();
    let composition = receipt
        .composition_requested
        .clone()
        .or_else(|| Some(receipt.composition.clone()));
    let treatment = RequestedTreatment {
        model_provider: model.map(|value| value.provider.clone()),
        model_name: model.map(|value| value.name.clone()),
        reasoning_effort: request.candidate.reasoning_effort.clone(),
        harness_name: Some(request.candidate.harness.clone()),
        harness_version: Some(request.candidate.harness_version.clone()),
        composition: composition.clone(),
        requested: json!({
            "model_provider": model.map(|value| value.provider.clone()),
            "model_name": model.map(|value| value.name.clone()),
            "harness_name": request.candidate.harness,
            "harness_version": request.candidate.harness_version,
            "composition": composition,
        }),
    };
    let identity_digest = canonical_json_sha256(
        &json!(["direct_harbor", receipt.crucible_run_id, receipt.trial_id]),
        "direct Harbor attempt identity",
    )?;
    let identity_hex = identity_digest
        .strip_prefix("sha256:")
        .unwrap_or(&identity_digest);
    let canonical_identity = format!("direct_harbor:{identity_hex}");
    Ok(AttemptRegistration {
        identity: AttemptIdentity {
            attempt_id: canonical_identity.clone(),
            idempotency_key: canonical_identity,
            source: "direct_harbor".to_string(),
            benchmark_id: receipt.campaign_id.clone(),
            task_id: Some(receipt.task_id.clone()),
        },
        definition,
        treatment,
        request_envelope: None,
    })
}

fn direct_harbor_outcome(
    request: &RunnerExchangeRequest,
    result: &RunnerExchangeResult,
    receipt: &CanonicalTaskReceipt,
    artifacts: Vec<crate::run_store::ledger::ArtifactPath>,
) -> crate::run_store::ledger::TerminalOutcome {
    use crate::run_store::ledger::{ScoreFields, TerminalOutcome, UsageFields};

    let (observed_model_provider, observed_model_name) = result
        .provenance
        .response_model
        .as_deref()
        .map(|value| {
            value
                .split_once('/')
                .map_or((None, Some(value.to_string())), |(provider, model)| {
                    (Some(provider.to_string()), Some(model.to_string()))
                })
        })
        .unwrap_or_else(|| {
            request
                .candidate
                .model
                .as_ref()
                .map_or((None, None), |model| {
                    (Some(model.provider.clone()), Some(model.name.clone()))
                })
        });
    let cost_usd = match (
        result.usage.as_ref().and_then(|value| value.cost_usd),
        receipt.grader_cost_usd,
    ) {
        (Some(provider), Some(grader)) => Some(provider + grader),
        (Some(provider), None) => Some(provider),
        (None, Some(grader)) => Some(grader),
        (None, None) => None,
    };
    let mut usage = result
        .usage
        .as_ref()
        .map_or_else(UsageFields::default, |value| {
            let input = value.input_tokens;
            let cache = value.cache_tokens;
            let output = value.output_tokens;
            UsageFields {
                input_tokens: input,
                cache_tokens: cache,
                output_tokens: output,
                latency_ms: Some(value.latency_ms),
                ..UsageFields::default()
            }
        });
    usage.cost_usd = cost_usd;
    let retryable = result.error.as_ref().map(|error| error.retryable);
    let runtime_failure = receipt
        .failure_code
        .as_deref()
        .and_then(harbor_reliability_policy)
        .is_some_and(|policy| {
            crucible_core::harbor_reliability_is_runtime(
                policy.class,
                policy.code,
                retryable.unwrap_or(policy.retryable),
            )
        });
    if receipt.trial_status == "reliability_failure" {
        return TerminalOutcome {
            status: if runtime_failure {
                "failed".to_string()
            } else {
                "invalid".to_string()
            },
            outcome: "unknown".to_string(),
            quality_eligible: false,
            failure_class: receipt.failure_class.clone(),
            failure_code: receipt.failure_code.clone(),
            retryable,
            observed_model_provider,
            observed_model_name,
            observed_reasoning_effort: observed_harbor_reasoning_effort(
                receipt.response_effort_attestation.as_deref(),
                receipt.provider_effort_resolved.as_deref(),
            ),
            observed_harness_name: Some(request.candidate.harness.clone()),
            observed_harness_version: Some(request.candidate.harness_version.clone()),
            observed_composition: Some(receipt.composition.clone()),
            usage,
            started_at: Some(result.provenance.started_at.clone()),
            finished_at: Some(result.provenance.finished_at.clone()),
            artifacts,
            ..TerminalOutcome::default()
        };
    }
    let passed = receipt.hard_pass == Some(true);
    TerminalOutcome {
        status: "completed".to_string(),
        outcome: if passed { "pass" } else { "fail" }.to_string(),
        quality_eligible: true,
        observed_model_provider,
        observed_model_name,
        observed_reasoning_effort: observed_harbor_reasoning_effort(
            receipt.response_effort_attestation.as_deref(),
            receipt.provider_effort_resolved.as_deref(),
        ),
        observed_harness_name: Some(request.candidate.harness.clone()),
        observed_harness_version: Some(request.candidate.harness_version.clone()),
        observed_composition: Some(receipt.composition.clone()),
        score: ScoreFields {
            metric: Some("hard_pass".to_string()),
            successes: Some(u64::from(passed)),
            sample_size: Some(1),
            point: receipt.task_points,
            ..ScoreFields::default()
        },
        usage,
        started_at: Some(result.provenance.started_at.clone()),
        finished_at: Some(result.provenance.finished_at.clone()),
        artifacts,
        ..TerminalOutcome::default()
    }
}

pub(crate) fn ingest_harbor_files(
    request_path: &Path,
    result_path: &Path,
    trial_path: &Path,
    grader_path: Option<&Path>,
    options: &HarborIngestOptions,
    db_path: &Path,
) -> Result<Value> {
    let (request, result, prepared) = prepare_harbor_ingest(
        request_path,
        result_path,
        trial_path,
        grader_path,
        options,
        db_path,
    )?;
    let registration = direct_harbor_registration(&request, &prepared.receipt, &prepared.trial)?;
    let artifacts = direct_harbor_artifacts(
        &options.root,
        request_path,
        result_path,
        trial_path,
        grader_path,
        &result,
        &prepared.receipt,
    )?;
    let outcome = direct_harbor_outcome(&request, &result, &prepared.receipt, artifacts);
    let prevalidated =
        match crate::run_store::prevalidate_harbor_trial(&options.root, &prepared.receipt) {
            Ok(prevalidated) => Some(prevalidated),
            Err(error) => {
                let is_terminal_replay = db_path.is_file()
                    && crate::run_store::ledger::show_attempt(
                        db_path,
                        &registration.identity.attempt_id,
                    )
                    .is_ok_and(|detail| {
                        crate::run_store::ledger::is_terminal_status(&detail.attempt.status)
                    });
                if !is_terminal_replay {
                    return Err(error);
                }
                None
            }
        };
    crate::run_store::ledger::register_and_claim_attempt(db_path, &registration)?;
    let projection = crate::run_store::HarborTrialProjection::new(
        &request,
        &result,
        &prepared.receipt,
        &prepared.trial,
        prevalidated.as_ref(),
    );
    let (finalized, persisted) = crate::run_store::finalize_and_project_harbor(
        db_path,
        &registration,
        &outcome,
        &options.root,
        projection,
    )
    .context("persisting direct Harbor result failed")?;
    let mut value = serde_json::to_value(persisted).context("serializing Harbor ingest receipt")?;
    value["attempt_id"] = Value::String(finalized.attempt_id);
    value["attempt_status"] = Value::String(finalized.status);
    value["attempt_outcome"] = Value::String(finalized.outcome);
    value["attempt_record_digest"] = Value::String(finalized.record_digest);
    value["attempt_reused"] = Value::Bool(finalized.reused);
    value["attempt_artifacts"] = serde_json::to_value(finalized.artifacts)?;
    Ok(value)
}

#[cfg(test)]
mod tests;
