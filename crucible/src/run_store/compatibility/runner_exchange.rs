use super::*;

pub(super) fn canonical_redacted_json<T: Serialize>(value: &T, label: &str) -> Result<String> {
    let value = serde_json::to_value(value).with_context(|| format!("serializing {label}"))?;
    let (value, _) = ledger::canonical_json(&value, label)?;
    serde_json::to_string(&value).with_context(|| format!("serializing redacted {label}"))
}
fn canonical_runner_exchange(
    conn: &Connection,
    registration: &AttemptRegistration,
) -> Result<Option<(RunnerExchangeRequest, RunnerExchangeResult)>> {
    let stored: Option<(String, String)> = conn
        .query_row(
            "SELECT status, record_json FROM eval_attempts WHERE attempt_id = ?1",
            params![registration.identity.attempt_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .context("loading canonical Runner Exchange attempt")?;
    let Some((status, record_json)) = stored else {
        return Ok(None);
    };
    if !ledger::is_terminal_status(&status) {
        return Ok(None);
    }
    let record: Value =
        serde_json::from_str(&record_json).context("parsing canonical Runner Exchange record")?;
    if record.pointer("/terminal/status").and_then(Value::as_str) != Some(status.as_str()) {
        bail!("canonical Runner Exchange status conflicts with its terminal record")
    }
    let expected_request = registration
        .request_envelope
        .as_ref()
        .context("Runner Exchange registration has no request envelope")?;
    let stored_request = record
        .get("request_envelope")
        .context("canonical Runner Exchange attempt has no request envelope")?;
    if stored_request != expected_request {
        bail!(
            "Runner Exchange retry conflicts with canonical request for attempt {}",
            registration.identity.attempt_id
        )
    }
    let stored_request: RunnerExchangeRequest = serde_json::from_value(stored_request.clone())
        .context("deserializing canonical Runner Exchange request")?;
    let result: RunnerExchangeResult = serde_json::from_value(
        record
            .pointer("/terminal/result_envelope")
            .cloned()
            .context("canonical Runner Exchange attempt has no result envelope")?,
    )
    .context("deserializing canonical Runner Exchange result")?;
    if let Err(errors) = result.validate_against(&stored_request) {
        bail!("canonical Runner Exchange result is malformed: {errors:?}")
    }
    Ok(Some((stored_request, result)))
}

/// Claim a Runner Exchange execution, import a legacy terminal row, or replay a stored result.
pub(crate) fn begin_runner_exchange(
    db_path: &Path,
    request: &RunnerExchangeRequest,
) -> Result<(ledger::RegisteredAttempt, Option<RunnerExchangeResult>)> {
    let registration = crate::runner_exchange::ledger_registration(request)?;
    {
        let mut conn = open_initialized(db_path)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("begin legacy Runner Exchange replay")?;
        let canonical_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM eval_attempts WHERE attempt_id = ?1)",
            params![registration.identity.attempt_id],
            |row| row.get(0),
        )?;
        let stored: Option<(String, String, String, String, String, String)> = if canonical_exists {
            None
        } else {
            tx.query_row(
                "SELECT MIN(request_json), MAX(request_json),
                        MIN(result_json), MAX(result_json), MIN(status), MAX(status)
                 FROM runner_exchange_records
                 WHERE invocation_id = ?1 AND exchange_id = ?2
                 HAVING COUNT(*) > 0",
                params![request.provenance.invocation_id, request.exchange_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()
            .context("looking up legacy Runner Exchange result")?
        };
        if let Some((
            stored_request,
            max_request,
            stored_result,
            max_result,
            stored_status,
            max_status,
        )) = stored
        {
            if stored_request != max_request
                || stored_result != max_result
                || stored_status != max_status
            {
                bail!(
                    "conflicting legacy Runner Exchange rows for invocation {} exchange {}",
                    request.provenance.invocation_id,
                    request.exchange_id
                )
            }
            let stored_request: RunnerExchangeRequest = serde_json::from_str(&stored_request)
                .context("deserializing legacy stored Runner Exchange request")?;
            let expected_request = serde_json::to_string(
                registration
                    .request_envelope
                    .as_ref()
                    .context("Runner Exchange registration has no request envelope")?,
            )
            .context("serializing Runner Exchange request envelope")?;
            if canonical_redacted_json(&stored_request, "legacy Runner Exchange request")?
                != expected_request
            {
                bail!(
                    "Runner Exchange retry conflicts with legacy stored request for invocation {} exchange {}",
                    request.provenance.invocation_id,
                    request.exchange_id
                )
            }
            let result: RunnerExchangeResult = serde_json::from_str(&stored_result)
                .context("deserializing legacy stored Runner Exchange result")?;
            if let Err(errors) = result.validate_against(request) {
                bail!("legacy stored Runner Exchange result is malformed: {errors:?}")
            }
            if stored_status != exchange_status_label(result.status) {
                bail!(
                    "legacy stored Runner Exchange status conflicts with its result for invocation {} exchange {}",
                    request.provenance.invocation_id,
                    request.exchange_id
                )
            }
            let mut outcome = crate::runner_exchange::ledger_outcome(&result)?;
            outcome.missing_artifacts = outcome
                .artifacts
                .drain(..)
                .map(|artifact| ledger::MissingArtifact {
                    kind: artifact.kind,
                    path: artifact.path.to_string_lossy().into_owned(),
                    reason: "legacy Runner Exchange row has no canonical CAS reference".into(),
                })
                .collect();
            ledger::import_terminal_attempt(&tx, &registration, &outcome, &[], now_unix_ms()?)?;
        }
        tx.commit()
            .context("commit legacy Runner Exchange replay")?;
    }
    let registered = ledger::register_and_claim_attempt(db_path, &registration)?;
    let result = if ledger::is_terminal_status(&registered.status) {
        let conn = open_initialized(db_path)?;
        Some(
            canonical_runner_exchange(&conn, &registration)?
                .context("terminal Runner Exchange attempt has no canonical result")?
                .1,
        )
    } else {
        None
    };
    Ok((registered, result))
}

pub(super) fn insert_runner_exchange_record(
    tx: &Transaction<'_>,
    request: &RunnerExchangeRequest,
    result: &RunnerExchangeResult,
    serialized: (&str, &str),
    now_ms: i64,
    requested: (Option<&str>, Option<&str>),
    census_receipt: Option<&CanonicalTaskReceipt>,
) -> Result<i64> {
    let (request_json, result_json) = serialized;
    let (composition_requested, effort_requested) = requested;
    let error_code = result.error.as_ref().map(|error| error.code.as_str());
    let retryable = result
        .error
        .as_ref()
        .map(|error| i64::from(error.retryable));
    let (model_provider, model_name) = request
        .candidate
        .model
        .as_ref()
        .map_or((None, None), |model| {
            (Some(model.provider.as_str()), Some(model.name.as_str()))
        });
    tx.execute(
        "INSERT INTO runner_exchange_records (
            invocation_id, exchange_id, task_id, repo, git_sha, adapter_name,
            adapter_version, adapter_digest, candidate_kind, harness,
            harness_version, composition_requested, effort_requested,
            agent_kwargs_digest, agent_kwargs_base_digest,
            agent_allowed_hosts_digest, cell_id, cell_run_id, task_set_digest,
            comparison_task_digest, task_set_size, retry_policy_digest,
            model_provider, model_name, status, error_code, retryable,
            started_at, finished_at, request_json, result_json, created_at_unix_ms
        ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
            ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25,
            ?26, ?27, ?28, ?29, ?30, ?31, ?32
        )",
        params![
            request.provenance.invocation_id,
            request.exchange_id,
            request.task_id,
            request.provenance.repo,
            request.provenance.git_sha,
            request.adapter.name,
            request.adapter.version,
            request.adapter.digest,
            candidate_kind_label(request.candidate.kind),
            request.candidate.harness,
            request.candidate.harness_version,
            composition_requested,
            effort_requested,
            census_receipt.map(|receipt| receipt.agent_kwargs_digest.as_str()),
            census_receipt.map(|receipt| receipt.agent_kwargs_base_digest.as_str()),
            census_receipt.map(|receipt| receipt.agent_allowed_hosts_digest.as_str()),
            census_receipt.map(|receipt| receipt.cell_id.as_str()),
            census_receipt.map(|receipt| receipt.cell_run_id.as_str()),
            census_receipt.map(|receipt| receipt.task_set_digest.as_str()),
            census_receipt.map(|receipt| receipt.comparison_task_digest.as_str()),
            census_receipt.map(|receipt| receipt.task_set_size as i64),
            census_receipt.map(|receipt| receipt.retry_policy_digest.as_str()),
            model_provider,
            model_name,
            exchange_status_label(result.status),
            error_code,
            retryable,
            result.provenance.started_at,
            result.provenance.finished_at,
            request_json,
            result_json,
            now_ms,
        ],
    )
    .context("inserting runner exchange receipt")?;
    Ok(tx.last_insert_rowid())
}

/// Persist the compatibility projection inside the owning storage transaction.
pub(in crate::run_store) fn persist_runner_exchange_projection_tx(
    tx: &Transaction<'_>,
    registration: &AttemptRegistration,
) -> Result<i64> {
    let (request, result) = canonical_runner_exchange(tx, registration)?
        .context("Runner Exchange canonical attempt must be finalized before projection")?;
    let request_json = canonical_redacted_json(&request, "runner exchange request")?;
    let result_json = canonical_redacted_json(&result, "runner exchange result")?;
    let composition_requested = request
        .adapter_payload
        .as_object()
        .and_then(|payload| {
            payload
                .get("composition_requested")
                .or_else(|| payload.get("composition"))
        })
        .and_then(Value::as_str);
    let effort_requested = request.candidate.reasoning_effort.as_deref();
    let existing: Option<(i64, String, String)> = tx
        .query_row(
            "SELECT record_id, request_json, result_json
             FROM runner_exchange_records
             WHERE invocation_id = ?1 AND exchange_id = ?2
             ORDER BY record_id
             LIMIT 1",
            params![request.provenance.invocation_id, request.exchange_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .context("checking Runner Exchange projection idempotency")?;
    if let Some((record_id, stored_request, stored_result)) = existing {
        if stored_request != request_json || stored_result != result_json {
            bail!(
                "conflicting Runner Exchange projection for invocation {} exchange {}",
                request.provenance.invocation_id,
                request.exchange_id
            )
        }
        return Ok(record_id);
    }
    insert_runner_exchange_record(
        tx,
        &request,
        &result,
        (&request_json, &result_json),
        now_unix_ms()?,
        (composition_requested, effort_requested),
        None,
    )
}

/// Finalize canonical Runner Exchange data and project its legacy row atomically.
pub(crate) fn finalize_and_project_runner_exchange(
    db_path: &Path,
    registration: &AttemptRegistration,
    outcome: &TerminalOutcome,
    source_root: &Path,
) -> Result<ledger::FinalizedAttempt> {
    ledger::finalize_attempt_with(db_path, registration, outcome, source_root, |tx| {
        persist_runner_exchange_projection_tx(tx, registration).map(|_| ())
    })
}
fn candidate_kind_label(kind: CandidateKind) -> &'static str {
    match kind {
        CandidateKind::Model => "model",
        CandidateKind::Agent => "agent",
        CandidateKind::Deterministic => "deterministic",
    }
}

fn exchange_status_label(status: ExchangeStatus) -> &'static str {
    match status {
        ExchangeStatus::Success => "success",
        ExchangeStatus::Refused => "refused",
        ExchangeStatus::Timeout => "timeout",
        ExchangeStatus::MalformedOutput => "malformed_output",
        ExchangeStatus::ExecutionError => "execution_error",
    }
}
