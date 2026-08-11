use super::*;
use crate::run_store::ledger::is_terminal_status;
use std::sync::atomic::{AtomicU64, Ordering};
static FALLBACK_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Execute one stdin request with durable registration and execution claim before provider work.
///
/// `begin` commits the normalized registration, claims provider execution, or returns the exact
/// stored result for a terminal retry. `finish` commits every result after execution.
pub fn execute_stdio_with<B, F>(
    root: &Path,
    executable_override: Option<&Path>,
    mut begin: B,
    mut finish: F,
) -> Result<()>
where
    B: FnMut(
        &RunnerExchangeRequest,
    ) -> Result<(
        crate::run_store::ledger::RegisteredAttempt,
        Option<RunnerExchangeResult>,
    )>,
    F: FnMut(&RunnerExchangeRequest, &RunnerExchangeResult) -> Result<()>,
{
    let request_wire = match read_stdin_bounded(MAX_REQUEST_BYTES) {
        Ok(bytes) => bytes,
        Err(error) => {
            let request = fallback_request(None);
            let result = fallback_failure(
                &request,
                "malformed_request",
                format!("reading request from stdin failed: {error}"),
                json!({}),
            );
            let (registered, stored_result) = begin(&request)?;
            return emit_after_registration(
                &request,
                registered,
                stored_result,
                result,
                &mut finish,
            );
        }
    };
    let request: RunnerExchangeRequest = match serde_json::from_slice(&request_wire) {
        Ok(request) => request,
        Err(error) => {
            let request = fallback_request(Some(&request_wire));
            let result = fallback_failure(
                &request,
                "malformed_request",
                "stdin is not a runner exchange request JSON object".to_string(),
                json!({"parse_error": error.to_string()}),
            );
            let (registered, stored_result) = begin(&request)?;
            return emit_after_registration(
                &request,
                registered,
                stored_result,
                result,
                &mut finish,
            );
        }
    };
    let (registered, stored_result) = begin(&request)?;
    if is_terminal_status(&registered.status) {
        return emit_result(
            stored_result.context("terminal Runner Exchange retry has no stored result")?,
        );
    }
    if !registered.execution_claimed {
        let result = refusal_result(
            &request,
            "already_executing",
            "runner exchange attempt is already executing".to_string(),
            json!({"status": registered.status}),
            None,
        );
        return emit_result(result);
    }

    let result = match request.validate() {
        Ok(()) => match execute_request(root, executable_override, &request) {
            Ok(result) => result,
            Err(error) => {
                refusal_result(&request, "driver_error", error.to_string(), json!({}), None)
            }
        },
        Err(errors) => refusal_result(
            &request,
            "invalid_request",
            "request does not conform to the exchange contract",
            json!({"validation": errors}),
            None,
        ),
    };
    finish_and_emit(&request, result, &mut finish)
}

fn emit_after_registration<F>(
    request: &RunnerExchangeRequest,
    registered: crate::run_store::ledger::RegisteredAttempt,
    stored_result: Option<RunnerExchangeResult>,
    result: RunnerExchangeResult,
    finish: &mut F,
) -> Result<()>
where
    F: FnMut(&RunnerExchangeRequest, &RunnerExchangeResult) -> Result<()>,
{
    if is_terminal_status(&registered.status) {
        return emit_result(
            stored_result.context("terminal Runner Exchange retry has no stored result")?,
        );
    }
    if !registered.execution_claimed {
        return emit_result(refusal_result(
            request,
            "already_executing",
            "runner exchange attempt is already executing".to_string(),
            json!({"status": registered.status}),
            None,
        ));
    }
    finish_and_emit(request, result, finish)
}

fn finish_and_emit<F>(
    request: &RunnerExchangeRequest,
    result: RunnerExchangeResult,
    finish: &mut F,
) -> Result<()>
where
    F: FnMut(&RunnerExchangeRequest, &RunnerExchangeResult) -> Result<()>,
{
    let mut stdout = std::io::stdout();
    finish_and_emit_to(&mut stdout, request, result, finish)
}

pub(super) fn finish_and_emit_to<W, F>(
    writer: &mut W,
    request: &RunnerExchangeRequest,
    result: RunnerExchangeResult,
    finish: &mut F,
) -> Result<()>
where
    W: Write,
    F: FnMut(&RunnerExchangeRequest, &RunnerExchangeResult) -> Result<()>,
{
    if let Err(error) = finish(request, &result) {
        let failure = refusal_result(
            request,
            "ledger_persistence_failed",
            "runner exchange result could not be persisted",
            json!({}),
            None,
        );
        finish(request, &failure)
            .context("persisting runner exchange failure receipt")
            .with_context(|| format!("original ledger persistence failed: {error:#}"))?;
        return Err(error.context("runner exchange result could not be persisted"));
    }
    emit_result_to(writer, result)
}

/// Normalize a Runner Exchange request for the durable attempt ledger.
pub(crate) fn ledger_registration(
    request: &RunnerExchangeRequest,
) -> Result<crate::run_store::ledger::AttemptRegistration> {
    use crate::run_store::ledger::{
        AttemptIdentity, AttemptRegistration, NormalizedDefinition, RequestedTreatment,
    };

    let identity_digest = canonical_json_sha256(
        &json!([request.provenance.invocation_id, request.exchange_id]),
        "Runner Exchange attempt identity",
    )?;
    let identity_hex = identity_digest
        .strip_prefix("sha256:")
        .unwrap_or(&identity_digest);
    let requested = json!({
        "adapter": request.adapter,
        "candidate": request.candidate,
        "authority": request.authority,
        "limits": request.limits,
        "adapter_payload": request.adapter_payload,
        "extra": request.extra,
    });
    let composition = request
        .adapter_payload
        .as_object()
        .and_then(|payload| {
            payload
                .get("composition_requested")
                .or_else(|| payload.get("composition"))
        })
        .and_then(Value::as_str)
        .map(str::to_string);
    let eval_id = if request.task_id.is_empty() {
        format!("runner_exchange:{identity_hex}")
    } else {
        request.task_id.clone()
    };
    Ok(AttemptRegistration {
        identity: AttemptIdentity {
            attempt_id: format!("runner_exchange:{identity_hex}"),
            idempotency_key: format!(
                "runner_exchange:{}:{}",
                request.provenance.invocation_id, request.exchange_id
            ),
            source: "runner_exchange".to_string(),
            benchmark_id: eval_id.clone(),
            task_id: Some(request.task_id.clone()),
        },
        definition: NormalizedDefinition {
            eval_id,
            schema_version: Some(request.schema_version.clone()),
            definition: json!({
                "schema_version": request.schema_version,
                "task_id": request.task_id,
                "input": request.input,
                "capabilities": request.capabilities,
                "trust": request.trust,
                "source": {
                    "repo": request.provenance.repo,
                    "git_sha": request.provenance.git_sha,
                },
            }),
            source_repo: Some(request.provenance.repo.clone()),
            source_revision: Some(request.provenance.git_sha.clone()),
        },
        treatment: RequestedTreatment {
            model_provider: request
                .candidate
                .model
                .as_ref()
                .map(|model| model.provider.clone()),
            model_name: request
                .candidate
                .model
                .as_ref()
                .map(|model| model.name.clone()),
            reasoning_effort: request.candidate.reasoning_effort.clone(),
            harness_name: Some(request.candidate.harness.clone()),
            harness_version: Some(request.candidate.harness_version.clone()),
            composition,
            requested,
        },
    })
}

/// Normalize a Runner Exchange result for terminal ledger finalization.
pub(crate) fn ledger_outcome(
    result: &RunnerExchangeResult,
) -> Result<crate::run_store::ledger::TerminalOutcome> {
    use crate::run_store::ledger::{ArtifactPath, ScoreFields, TerminalOutcome, UsageFields};

    let (status, outcome, quality_eligible) = match result.status {
        ExchangeStatus::Success => ("completed", "unknown", false),
        ExchangeStatus::Timeout | ExchangeStatus::ExecutionError => ("failed", "unknown", false),
        ExchangeStatus::Refused | ExchangeStatus::MalformedOutput => ("invalid", "unknown", false),
    };
    let (failure_class, failure_code, retryable) =
        result.error.as_ref().map_or((None, None, None), |error| {
            (
                Some(
                    match result.status {
                        ExchangeStatus::Refused => "refused",
                        ExchangeStatus::Timeout => "timeout",
                        ExchangeStatus::MalformedOutput => "malformed_output",
                        ExchangeStatus::ExecutionError => "execution_error",
                        ExchangeStatus::Success => "error",
                    }
                    .to_string(),
                ),
                Some(error.code.clone()),
                Some(error.retryable),
            )
        });
    let (observed_model_provider, observed_model_name) = result
        .provenance
        .response_model
        .as_deref()
        .map(|model| {
            model
                .split_once('/')
                .map_or((None, Some(model.to_string())), |(provider, name)| {
                    (Some(provider.to_string()), Some(name.to_string()))
                })
        })
        .unwrap_or((None, None));
    let observed_composition = result
        .extra
        .get("composition")
        .or_else(|| result.extra.get("composition_resolved"))
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(TerminalOutcome {
        status: status.to_string(),
        outcome: outcome.to_string(),
        quality_eligible,
        failure_class,
        failure_code,
        retryable,
        observed_model_provider,
        observed_model_name,
        observed_reasoning_effort: result
            .candidate
            .reasoning_effort
            .clone()
            .filter(|value| !value.is_empty()),
        observed_harness_name: Some(result.candidate.harness.clone()),
        observed_harness_version: Some(result.candidate.harness_version.clone()),
        observed_composition,
        judge_calibration_status: None,
        score: ScoreFields::default(),
        usage: result
            .usage
            .as_ref()
            .map_or_else(UsageFields::default, |usage| {
                let input = usage.input_tokens;
                let cache = usage.cache_tokens;
                let output = usage.output_tokens;
                UsageFields {
                    input_tokens: input,
                    cache_tokens: cache,
                    output_tokens: output,
                    cost_usd: usage.cost_usd,
                    latency_ms: Some(usage.latency_ms),
                }
            }),
        decision: None,
        started_at: Some(result.provenance.started_at.clone()),
        finished_at: Some(result.provenance.finished_at.clone()),
        artifacts: result
            .evidence
            .iter()
            .map(|evidence| ArtifactPath {
                kind: evidence.kind.clone(),
                path: PathBuf::from(&evidence.path),
                expected_sha256: Some(evidence.sha256.clone()),
                media_type: Some(evidence.media_type.clone()),
                required: true,
            })
            .collect(),
        missing_artifacts: Vec::new(),
    })
}
/// Finalize the normalized attempt and compatibility envelope atomically.
pub(crate) fn finalize_and_project(
    db_path: &Path,
    root: &Path,
    request: &RunnerExchangeRequest,
    result: &RunnerExchangeResult,
) -> Result<()> {
    let registration = ledger_registration(request)?;
    let outcome = ledger_outcome(result)?;
    crate::run_store::ledger::finalize_attempt_with(
        db_path,
        &registration,
        &outcome,
        root,
        |tx| {
            crate::run_store::persist_runner_exchange_projection_tx(
                tx,
                &registration,
                request,
                result,
            )?;
            Ok(())
        },
    )?;
    Ok(())
}

fn emit_result_to<W: Write>(writer: &mut W, result: RunnerExchangeResult) -> Result<()> {
    serde_json::to_writer_pretty(&mut *writer, &result)
        .context("serializing runner exchange result")?;
    writeln!(writer).context("writing runner exchange result")?;
    if result.status == ExchangeStatus::Success {
        Ok(())
    } else {
        bail!("runner exchange finished with status {:?}", result.status)
    }
}

fn emit_result(result: RunnerExchangeResult) -> Result<()> {
    let mut stdout = std::io::stdout();
    emit_result_to(&mut stdout, result)
}

fn fallback_request(seed: Option<&[u8]>) -> RunnerExchangeRequest {
    let counter = FALLBACK_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = Sha256::new();
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(counter.to_le_bytes());
    if let Some(seed) = seed {
        hasher.update(seed);
    }
    let zero_digest = format!("sha256:{}", "0".repeat(64));
    let exchange_id = format!("malformed:{:x}", hasher.finalize());
    RunnerExchangeRequest {
        schema_version: crucible_core::RUNNER_EXCHANGE_REQUEST_SCHEMA.to_string(),
        exchange_id,
        task_id: "unknown".to_string(),
        adapter: crucible_core::AdapterIdentity {
            name: "unknown".to_string(),
            version: "0".to_string(),
            digest: zero_digest.clone(),
        },
        candidate: crucible_core::CandidateIdentity {
            kind: crucible_core::CandidateKind::Deterministic,
            harness: "unknown".to_string(),
            harness_version: "0".to_string(),
            model: None,
            prompt_hash: None,
            reasoning_effort: None,
            toolset_hash: None,
        },
        capabilities: vec!["stdio".to_string()],
        input: crucible_core::ExchangeInput {
            workspace: ".".to_string(),
            instruction: None,
            context: Vec::new(),
            digest: zero_digest,
        },
        authority: crucible_core::ExchangeAuthority {
            filesystem_roots: vec![".".to_string()],
            network: NetworkAuthority::Deny,
            allowed_hosts: Vec::new(),
            credential_refs: Vec::new(),
        },
        limits: crucible_core::ExchangeLimits {
            timeout_ms: 1,
            max_output_bytes: 1,
            cpu_millicores: 1,
            memory_mb: 1,
            storage_mb: 1,
        },
        provenance: crucible_core::ExchangeRequestProvenance {
            repo: "unknown".to_string(),
            git_sha: "0".repeat(40),
            invocation_id: "unknown".to_string(),
        },
        trust: crucible_core::ExchangeTrustRequirements {
            required_evidence_kinds: Vec::new(),
            require_transcript: false,
            require_usage: false,
            require_cost: false,
            require_response_model: false,
        },
        adapter_payload: Value::Null,
        extra: BTreeMap::new(),
    }
}

fn fallback_failure(
    request: &RunnerExchangeRequest,
    code: &str,
    message: String,
    detail: Value,
) -> RunnerExchangeResult {
    failure_result(
        request,
        ExchangeStatus::Refused,
        code,
        message,
        detail,
        FailureExecution {
            started_at: None,
            finished_at: None,
            exit_code: None,
        },
    )
}
