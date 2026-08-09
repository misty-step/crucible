use super::*;
/// Execute one stdin request, pass the exact request/result pair to `persist`,
/// then print exactly one result envelope.
pub fn execute_stdio_with<F>(
    root: &Path,
    executable_override: Option<&Path>,
    persist: F,
) -> Result<()>
where
    F: FnMut(&RunnerExchangeRequest, &RunnerExchangeResult) -> Result<()>,
{
    let request_wire = match read_stdin_bounded(MAX_REQUEST_BYTES) {
        Ok(bytes) => bytes,
        Err(error) => {
            let request = fallback_request();
            let result = fallback_failure(
                &request,
                "malformed_request",
                format!("reading request from stdin failed: {error}"),
                json!({}),
            );
            return persist_and_emit(&request, result, persist);
        }
    };
    let request: RunnerExchangeRequest = match serde_json::from_slice(&request_wire) {
        Ok(request) => request,
        Err(error) => {
            let request = fallback_request();
            let result = fallback_failure(
                &request,
                "malformed_request",
                "stdin is not a runner exchange request JSON object".to_string(),
                json!({"parse_error": error.to_string()}),
            );
            return persist_and_emit(&request, result, persist);
        }
    };
    if let Err(errors) = request.validate() {
        let result = refusal_result(
            &request,
            "invalid_request",
            "request does not conform to the exchange contract",
            json!({"validation": errors}),
            None,
        );
        return persist_and_emit(&request, result, persist);
    }

    let result = match execute_request(root, executable_override, &request) {
        Ok(result) => result,
        Err(error) => refusal_result(&request, "driver_error", error.to_string(), json!({}), None),
    };
    persist_and_emit(&request, result, persist)
}

fn persist_and_emit<F>(
    request: &RunnerExchangeRequest,
    result: RunnerExchangeResult,
    mut persist: F,
) -> Result<()>
where
    F: FnMut(&RunnerExchangeRequest, &RunnerExchangeResult) -> Result<()>,
{
    if let Err(error) = persist(request, &result) {
        let failure = refusal_result(
            request,
            "ledger_persistence_failed",
            "runner exchange result could not be persisted",
            json!({}),
            None,
        );
        persist(request, &failure)
            .context("persisting runner exchange failure receipt")
            .with_context(|| format!("original ledger persistence failed: {error:#}"))?;
        return emit_result(failure)
            .with_context(|| format!("original ledger persistence failed: {error:#}"));
    }
    emit_result(result)
}

fn emit_result(result: RunnerExchangeResult) -> Result<()> {
    serde_json::to_writer_pretty(std::io::stdout(), &result)
        .context("serializing runner exchange result")?;
    println!();
    if result.status == ExchangeStatus::Success {
        Ok(())
    } else {
        bail!("runner exchange finished with status {:?}", result.status)
    }
}

fn fallback_request() -> RunnerExchangeRequest {
    let zero_digest = format!("sha256:{}", "0".repeat(64));
    RunnerExchangeRequest {
        schema_version: crucible_core::RUNNER_EXCHANGE_REQUEST_SCHEMA.to_string(),
        exchange_id: "unknown".to_string(),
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
