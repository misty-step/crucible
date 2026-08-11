//! Legacy report imports and compatibility projections over canonical ledger state.
//!
//! Dependencies point from this module to [`super::ledger`], never back from the
//! canonical ledger into compatibility code.

use super::*;

static INVOCATION_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub(super) struct EvidenceMetadata {
    runner_kind: Option<String>,
    config_id: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    evidence_path: Option<String>,
    spec_path: Option<String>,
    /// Pointer to a `crucible.trace.v1` artifact recognized among this run's
    /// artifacts (backlog 030). `None` when no artifact carries that schema.
    trace_path: Option<String>,
    temperature: Option<f64>,
    max_output_units: Option<u64>,
    /// Agent harness identity, e.g. `claude-code` (backlog 027).
    harness: Option<String>,
    /// Tool ids available to the harness, stored as a JSON array string —
    /// the same shape [`StoredRun::tool_allowlist`] parses back out of.
    tool_allowlist: Option<String>,
    /// One structured Daedalus execution or scorer failure. Individual trial
    /// rows retain every detail; legacy report import also normalizes this field.
    pub(super) reliability_failure: Option<ReliabilityFailure>,
    prompt_tasks: Vec<PromptTaskInsert>,
    /// Per-task Harbor outcomes, present when the evidence is
    /// `crucible.harbor_run_evidence.v1` (backlog/Powder crucible-034).
    harbor_tasks: Vec<HarborTaskInsert>,
    /// A judge's calibration measurement from this run, when the evidence is
    /// `crucible.agentic_judge_evidence.v1` and carries a non-null
    /// `calibration` (backlog 029). Upserted into `judge_licences` so a
    /// judge's unlock state is queryable across runs by
    /// [`crucible_core::judge_licence_key`], not recomputed from scratch and
    /// discarded each run.
    judge_licence: Option<JudgeLicenceInsert>,
    /// [`StoredRun::trusted`] (backlog 971): `true` unless this evidence is an
    /// `agentic_judge` run whose `calibration` was missing or
    /// `unlocked: false`. Set in [`EvidenceMetadata::default`] and only ever
    /// overridden downward by `merge_prompt_metadata` for a judge run — a run
    /// with no judge evidence at all never has a reason to distrust itself.
    trusted: bool,
    /// [`StoredRun::scoring_id`] (backlog 974): the grader/scoring-method
    /// identity already folded into `config_id` — carried as its own field
    /// too so `compare_configs` can test "did only the scoring axis differ"
    /// without parsing the `config_id` string. Empty for runner kinds this
    /// does not apply to (`harbor_task`).
    scoring_id: String,
    /// [`StoredRun::resource_envelope`] (backlog 974): the raw
    /// [`crucible_core::ResourceEnvelope`] JSON declared by an env-backed
    /// (`harbor_task`) run's sandbox config, when one was declared. `None`
    /// for every other runner kind, and for a `harbor_task` run whose corpus
    /// author never configured one.
    resource_envelope: Option<String>,
    harbor_version: Option<String>,
    harbor_composition: Option<String>,
    harbor_reasoning_effort: Option<String>,
    harbor_network_authority: Option<String>,
    harbor_agent_kwargs_digest: Option<String>,
    harbor_agent_allowed_hosts_digest: Option<String>,
}

impl Default for EvidenceMetadata {
    fn default() -> Self {
        EvidenceMetadata {
            runner_kind: None,
            config_id: None,
            provider: None,
            model: None,
            evidence_path: None,
            spec_path: None,
            trace_path: None,
            temperature: None,
            max_output_units: None,
            harness: None,
            tool_allowlist: None,
            harbor_version: None,
            harbor_composition: None,
            harbor_reasoning_effort: None,
            harbor_network_authority: None,
            harbor_agent_kwargs_digest: None,
            harbor_agent_allowed_hosts_digest: None,
            reliability_failure: None,
            prompt_tasks: Vec::new(),
            harbor_tasks: Vec::new(),
            judge_licence: None,
            trusted: true,
            scoring_id: String::new(),
            resource_envelope: None,
        }
    }
}

#[derive(Debug, Clone)]
struct JudgeLicenceInsert {
    licence_key: String,
    judge_model: String,
    unlocked: bool,
    n: u64,
    agreement: f64,
    cohen_kappa: f64,
    false_positive_rate: f64,
    false_negative_rate: f64,
    unlock_threshold: f64,
    self_evaluation_bias_risk: bool,
    generator_id: Option<String>,
    calibration_json: String,
}

#[derive(Debug, Clone)]
struct PromptTaskInsert {
    task_id: String,
    class: Option<String>,
    pass_metric: Option<String>,
    pass_k: Option<u64>,
    passed: bool,
    quality_eligible: bool,
    latency_ms: Option<u64>,
    response_id: Option<String>,
    requested_model: Option<String>,
    response_model: Option<String>,
    prompt_hash: Option<String>,
    rubric_hash: Option<String>,
    tracked_results_json: String,
    input_units: Option<u64>,
    output_units: Option<u64>,
    total_units: Option<u64>,
    cost_usd: Option<f64>,
    output_text: Option<String>,
    evidence_json: String,
}

#[derive(Debug, Clone)]
struct HarborTaskInsert {
    task_id: String,
    comparison_task_digest: Option<String>,
    quality_eligible: bool,
    passed: bool,
    reward: f64,
    reward_breakdown_json: String,
    reliability_failure_json: Option<String>,
    agent_name: String,
    harbor_task_ref: String,
    latency_ms: Option<u64>,
    verifier_summary: Option<String>,
    artifacts_json: String,
    evidence_json: String,
}

fn new_invocation_id(now_ms: i64) -> String {
    let counter = INVOCATION_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("run-{now_ms}-{}-{counter}", std::process::id())
}

/// Import a legacy run report and normalize its terminal fields from report
/// evidence. Registered ordinary execution must use
/// [`persist_report_with_registration`] with its typed terminal outcome.
pub fn persist_report(db_path: &Path, report: &RunReport) -> Result<PersistedReport> {
    persist_report_with_registrations(db_path, report, None, None)
}

/// Persist a report while reusing its pre-execution registration and canonical
/// typed terminal outcome.
pub(crate) fn persist_report_with_registration(
    db_path: &Path,
    report: &RunReport,
    registration: &AttemptRegistration,
    terminal_outcome: &TerminalOutcome,
) -> Result<PersistedReport> {
    persist_report_with_registrations(db_path, report, Some(registration), Some(terminal_outcome))
}

fn persist_report_with_registrations(
    db_path: &Path,
    report: &RunReport,
    registration: Option<&AttemptRegistration>,
    terminal_outcome: Option<&TerminalOutcome>,
) -> Result<PersistedReport> {
    validate_db_write_path(db_path)?;
    if registration.is_some() && report.evals.len() != 1 {
        bail!(
            "registered report cardinality must be exactly one eval (got {})",
            report.evals.len()
        );
    }
    if registration.is_some() != terminal_outcome.is_some() {
        bail!("registered report persistence requires one typed terminal outcome");
    }
    let mut conn = open_initialized(db_path)?;
    let report_json = serde_json::to_string(report).context("serializing run report")?;
    let invocation_id = match registration {
        Some(registration) => registered_invocation_id(registration),
        None => new_invocation_id(now_unix_ms()?),
    };
    let run_report_path = Path::new(&report.output_dir)
        .join("run-report.json")
        .display()
        .to_string();
    if registration.is_some() {
        let existing_json: Option<String> = conn
            .query_row(
                "SELECT report_json FROM invocations WHERE invocation_id = ?1",
                params![invocation_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(existing_json) = existing_json {
            if existing_json != report_json {
                bail!("registered invocation {invocation_id} conflicts with existing report JSON");
            }
            return existing_persisted_report(&conn, db_path, &invocation_id);
        }
    }
    let now_ms = now_unix_ms()?;
    let mut created = Vec::<ledger::CreatedCasObject>::new();
    let result = (|| -> Result<PersistedReport> {
        let staged_artifacts = report
            .evals
            .iter()
            .map(|eval| {
                let metadata = extract_metadata(eval)?;
                if metadata.runner_kind.as_deref() == Some("harbor_task") {
                    return Ok(Vec::new());
                }
                let paths = eval
                    .artifacts
                    .iter()
                    .map(|path| ArtifactPath {
                        kind: artifact_kind(path).to_string(),
                        path: PathBuf::from(path),
                        expected_sha256: None,
                        media_type: None,
                        required: true,
                    })
                    .collect::<Vec<_>>();
                ledger::stage_artifacts(db_path, &paths, &mut created)
            })
            .collect::<Result<Vec<_>>>()?;
        ledger::publish_staged_objects(&mut created)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("opening run-store transaction")?;
        tx.execute(
            "INSERT INTO invocations (
                invocation_id, created_at_unix_ms, output_dir, run_report_path,
                report_schema_version, report_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                invocation_id,
                now_ms,
                report.output_dir,
                run_report_path,
                report.schema_version,
                report_json
            ],
        )
        .context("inserting run invocation")?;

        let mut prompt_task_results = 0usize;
        let mut harbor_task_results = 0usize;
        for (index, eval) in report.evals.iter().enumerate() {
            let metadata = extract_metadata(eval)?;
            let run_id = format!("{}:{}", invocation_id, eval.id);
            let eval_json = serde_json::to_string(eval).context("serializing eval report")?;
            let runner_kind = metadata
                .runner_kind
                .clone()
                .unwrap_or_else(|| "built_in".to_string());
            let config_id = metadata
                .config_id
                .clone()
                .unwrap_or_else(|| "built-in".to_string());
            let (run_record, evaluation_card) = materialize_run_record(&MaterializeInput {
                eval,
                metadata: &metadata,
                run_id: &run_id,
                runner_kind: &runner_kind,
                config_id: &config_id,
                now_ms,
                output_dir: &report.output_dir,
                run_report_path: &run_report_path,
            })?;
            let run_record_json =
                serde_json::to_string(&run_record).context("serializing run record")?;
            let evaluation_card_json =
                serde_json::to_string(&evaluation_card).context("serializing evaluation card")?;
            // Store no response identity when tasks disagree or report none.
            let response_model = provenance_model_version(&metadata);
            // Factory-fleet ff-s1: best-effort git provenance, captured from the
            // spec file's containing directory (never the process CWD) so a
            // CLI/MCP invocation from anywhere still records the right repo.
            let (git_sha, repo) = git_provenance(metadata.spec_path.as_deref());
            let registration = registration
                .cloned()
                .unwrap_or_else(|| AttemptRegistration {
                    identity: AttemptIdentity {
                        attempt_id: format!("ordinary:{run_id}"),
                        idempotency_key: format!("ordinary:{run_id}"),
                        source: "crucible.persist_report".to_string(),
                        benchmark_id: eval.id.clone(),
                        task_id: None,
                    },
                    definition: normalized_definition(
                        eval,
                        report.schema_version,
                        &metadata,
                        repo.as_deref(),
                        git_sha.as_deref(),
                    ),
                    treatment: normalized_treatment(&metadata, &runner_kind, &config_id),
                    request_envelope: None,
                });
            let canonical_terminal = terminal_outcome
                .cloned()
                .unwrap_or_else(|| normalized_terminal_outcome(eval, &metadata));
            tx.execute(
                "INSERT INTO run_records (
                run_id, invocation_id, ordinal, benchmark_id, title, runner_kind,
                config_id, provider, model, created_at_unix_ms, output_dir,
                run_report_path, evidence_path, spec_path, score_metric, successes,
                n, point, lower, upper, confidence, score_method, eval_json,
                harness, tool_allowlist, trace_path, trusted, response_model,
                scoring_id, resource_envelope, git_sha, repo
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28,
                ?29, ?30, ?31, ?32
            )",
                params![
                    run_id,
                    invocation_id,
                    to_i64(index)?,
                    eval.id,
                    eval.title,
                    runner_kind,
                    config_id,
                    metadata.provider,
                    metadata.model,
                    now_ms,
                    report.output_dir,
                    run_report_path,
                    metadata.evidence_path,
                    metadata.spec_path,
                    eval.score.metric,
                    to_i64(eval.score.successes)?,
                    to_i64(eval.score.n)?,
                    eval.score.point,
                    eval.score.lower,
                    eval.score.upper,
                    eval.score.confidence,
                    eval.score.method,
                    eval_json,
                    metadata.harness,
                    metadata.tool_allowlist,
                    metadata.trace_path,
                    metadata.trusted,
                    response_model,
                    metadata.scoring_id,
                    metadata.resource_envelope,
                    git_sha,
                    repo
                ],
            )
            .with_context(|| format!("inserting run record for {}", eval.id))?;

            for artifact in &eval.artifacts {
                tx.execute(
                    "INSERT INTO run_artifacts (run_id, path, kind)
                 VALUES (?1, ?2, ?3)",
                    params![run_id, artifact, artifact_kind(artifact)],
                )
                .with_context(|| format!("inserting artifact pointer {artifact}"))?;
            }

            tx.execute(
                "INSERT INTO run_record_materializations (
                run_id, run_record_schema_version, run_record_json,
                evaluation_card_schema_version, evaluation_card_json
            ) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    run_id,
                    run_record.schema_version,
                    run_record_json,
                    evaluation_card.schema_version,
                    evaluation_card_json
                ],
            )
            .with_context(|| format!("inserting durable run record for {}", eval.id))?;

            if let Some(licence) = &metadata.judge_licence {
                upsert_judge_licence(&tx, licence, &run_id, now_ms)?;
            }

            for task in metadata.prompt_tasks {
                tx.execute(
                "INSERT INTO prompt_task_results (
                    run_id, task_id, task_class, passed, quality_eligible, latency_ms, response_id,
                    requested_model, response_model, prompt_hash, rubric_hash,
                    pass_metric, pass_k, tracked_results_json, prompt_tokens, completion_tokens, total_tokens,
                    cost_usd, output_text, evidence_json
                ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                    ?14, ?15, ?16, ?17, ?18, ?19, ?20
                )",
                params![
                    run_id,
                    task.task_id,
                    task.class,
                    if task.passed { 1i64 } else { 0i64 },
                    if task.quality_eligible { 1i64 } else { 0i64 },
                    opt_i64(task.latency_ms)?,
                    task.response_id,
                    task.requested_model,
                    task.response_model,
                    task.prompt_hash,
                    task.rubric_hash,
                    task.pass_metric,
                    opt_i64(task.pass_k)?,
                    task.tracked_results_json,
                    opt_i64(task.input_units)?,
                    opt_i64(task.output_units)?,
                    opt_i64(task.total_units)?,
                    task.cost_usd,
                    task.output_text,
                    task.evidence_json
                ],
            )
            .context("inserting prompt task result")?;
                prompt_task_results += 1;
            }

            for task in metadata.harbor_tasks {
                tx.execute(
                    "INSERT INTO harbor_task_results (
                    run_id, task_id, comparison_task_digest, passed, reward, reward_breakdown_json,
                    agent_name, harbor_task_ref, latency_ms, verifier_summary,
                    artifacts_json, quality_eligible, reliability_failure_json, evidence_json
                ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14
                )",
                    params![
                        run_id,
                        task.task_id,
                        task.comparison_task_digest,
                        if task.passed { 1i64 } else { 0i64 },
                        task.reward,
                        task.reward_breakdown_json,
                        task.agent_name,
                        task.harbor_task_ref,
                        opt_i64(task.latency_ms)?,
                        task.verifier_summary,
                        task.artifacts_json,
                        if task.quality_eligible { 1i64 } else { 0i64 },
                        task.reliability_failure_json,
                        task.evidence_json
                    ],
                )
                .context("inserting harbor task result")?;
                harbor_task_results += 1;
            }
            if runner_kind != "harbor_task" {
                ledger::import_terminal_attempt(
                    &tx,
                    &registration,
                    &canonical_terminal,
                    &staged_artifacts[index],
                    now_ms,
                )
                .with_context(|| format!("importing normalized report attempt for {}", eval.id))?;
            }
        }
        tx.commit().context("committing run-store transaction")?;
        ledger::remove_staged_objects(&created)?;
        Ok(PersistedReport {
            schema_version: RUN_STORE_SCHEMA,
            db: db_path.display().to_string(),
            invocation_id,
            output_dir: report.output_dir.clone(),
            run_report: run_report_path,
            run_records: report.evals.len(),
            prompt_task_results,
            harbor_task_results,
        })
    })();
    match result {
        Ok(report) => Ok(report),
        Err(error) => {
            if let Err(cleanup_error) = ledger::cleanup_created_objects(db_path, &created) {
                return Err(error.context(format!("CAS cleanup failed: {cleanup_error:#}")));
            }
            Err(error)
        }
    }
}
fn registered_invocation_id(registration: &AttemptRegistration) -> String {
    format!(
        "ordinary:{}",
        stable_hash_bytes([
            &b"crucible.ordinary.invocation.v1"[..],
            registration.identity.attempt_id.as_bytes(),
        ])
    )
}

fn existing_persisted_report(
    conn: &Connection,
    db_path: &Path,
    invocation_id: &str,
) -> Result<PersistedReport> {
    let (output_dir, run_report, run_records, prompt_task_results, harbor_task_results): (
        String,
        String,
        i64,
        i64,
        i64,
    ) = conn
        .query_row(
            "SELECT i.output_dir, i.run_report_path,
                    (SELECT COUNT(*) FROM run_records r
                     WHERE r.invocation_id = i.invocation_id),
                    (SELECT COUNT(*) FROM prompt_task_results p
                     JOIN run_records r ON r.run_id = p.run_id
                     WHERE r.invocation_id = i.invocation_id),
                    (SELECT COUNT(*) FROM harbor_task_results h
                     JOIN run_records r ON r.run_id = h.run_id
                     WHERE r.invocation_id = i.invocation_id)
             FROM invocations i
             WHERE i.invocation_id = ?1",
            params![invocation_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .context("querying existing run invocation")?;
    Ok(PersistedReport {
        schema_version: RUN_STORE_SCHEMA,
        db: db_path.display().to_string(),
        invocation_id: invocation_id.to_string(),
        output_dir,
        run_report,
        run_records: usize::try_from(run_records).context("run record count is negative")?,
        prompt_task_results: usize::try_from(prompt_task_results)
            .context("prompt task count is negative")?,
        harbor_task_results: usize::try_from(harbor_task_results)
            .context("Harbor task count is negative")?,
    })
}

fn canonical_redacted_json<T: Serialize>(value: &T, label: &str) -> Result<String> {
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

fn insert_runner_exchange_record(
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
pub(super) fn persist_runner_exchange_projection_tx(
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

/// Persist one completed Harbor trial as one normal run row, its deterministic
/// task outcome, immutable exchange envelopes, and one canonical census receipt.
/// Every insert shares one SQLite transaction; duplicate run/trial identities
/// fail before any evidence becomes visible.
pub(super) fn harbor_receipt_config_id(receipt: &CanonicalTaskReceipt) -> String {
    let network_authority = [
        receipt.network_mode.as_str(),
        receipt.transport_network_mode.as_str(),
        receipt.network_enforcement.as_str(),
        receipt.task_network_enforcement.as_str(),
    ]
    .join("|");
    let identity = BTreeMap::from([
        ("harbor_version", receipt.harness_version.clone()),
        ("composition", receipt.composition.clone()),
        (
            "model_requested",
            receipt.model_requested.clone().unwrap_or_default(),
        ),
        (
            "model_resolved",
            receipt.provider_route_resolved.clone().unwrap_or_default(),
        ),
        (
            "reasoning_effort",
            receipt.effort_requested.clone().unwrap_or_default(),
        ),
        (
            "effort_resolved",
            receipt.provider_effort_resolved.clone().unwrap_or_default(),
        ),
        ("network_authority", network_authority),
        (
            "agent_kwargs_base_digest",
            receipt.agent_kwargs_base_digest.clone(),
        ),
        (
            "agent_allowed_hosts_digest",
            receipt.agent_allowed_hosts_digest.clone(),
        ),
        ("retry_policy_digest", receipt.retry_policy_digest.clone()),
        ("task_set_digest", receipt.task_set_digest.clone()),
        (
            "tool_manifest_digest",
            receipt.tool_manifest_digest.clone().unwrap_or_default(),
        ),
        ("task_set_size", receipt.task_set_size.to_string()),
    ]);
    format!(
        "harbor:{}:json={}",
        receipt.harness,
        serde_json::to_string(&identity).expect("Harbor identity map is serializable")
    )
}
fn content_ref_parts(field: &str, value: &str) -> Result<(String, String)> {
    let (digest, relative) = value
        .split_once('@')
        .with_context(|| format!("census receipt {field} must use a content reference"))?;
    let hex = digest
        .strip_prefix("sha256:")
        .with_context(|| format!("census receipt {field} must use sha256 content identity"))?;
    if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("census receipt {field} has an invalid sha256 content identity");
    }
    Ok((hex.to_ascii_lowercase(), relative.replace('\\', "/")))
}

fn content_ref_path(root: &Path, field: &str, value: &str) -> Result<PathBuf> {
    let (_, relative) = content_ref_parts(field, value)?;
    let root = std::fs::canonicalize(root)
        .with_context(|| format!("canonicalizing census root {}", root.display()))?;
    let path = root.join(relative);
    let path = std::fs::canonicalize(&path)
        .with_context(|| format!("resolving census receipt {field} path {}", path.display()))?;
    if !path.starts_with(&root) {
        anyhow::bail!("census receipt {field} path escapes ingest root");
    }
    if !path.is_file() {
        anyhow::bail!(
            "census receipt {field} path is not a file: {}",
            path.display()
        );
    }
    Ok(path)
}

fn normalized_source_name(value: &str) -> String {
    value
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
}

fn projected_content_ref(
    field: &str,
    value: &str,
    staged: &[crate::run_store::ledger::ArtifactReference],
) -> Result<String> {
    let (hex, relative) = content_ref_parts(field, value)?;
    let expected_uri = format!("cas://sha256/{hex}");
    let artifact = staged
        .iter()
        .find(|artifact| {
            artifact.sha256.eq_ignore_ascii_case(&hex)
                && artifact
                    .source_name
                    .as_deref()
                    .map(normalized_source_name)
                    .as_deref()
                    == Some(relative.as_str())
        })
        .with_context(|| {
            format!(
                "census receipt {field} content object {value:?} was not staged by the canonical Harbor attempt"
            )
        })?;
    if artifact.cas_uri != expected_uri {
        bail!(
            "staged Harbor artifact {} has non-canonical CAS URI {}",
            artifact.sha256,
            artifact.cas_uri
        );
    }
    Ok(artifact.cas_uri.clone())
}

fn projected_optional_content_ref(
    field: &str,
    value: Option<&String>,
    staged: &[crate::run_store::ledger::ArtifactReference],
) -> Result<Option<String>> {
    value
        .map(|value| projected_content_ref(field, value, staged))
        .transpose()
}

#[derive(Debug, Clone)]
struct ProjectedHarborRefs {
    request_ref: String,
    result_ref: String,
    failure_detail_ref: Option<String>,
    grader_receipt_ref: Option<String>,
    transcript_ref: Option<String>,
    evidence_refs: Vec<String>,
}

fn projected_harbor_refs(
    receipt: &CanonicalTaskReceipt,
    staged: &[crate::run_store::ledger::ArtifactReference],
) -> Result<ProjectedHarborRefs> {
    let request_ref = receipt
        .runner_exchange_request_ref
        .as_deref()
        .context("census receipt is missing runner exchange request reference")?;
    let result_ref = receipt
        .runner_exchange_result_ref
        .as_deref()
        .context("census receipt is missing runner exchange result reference")?;
    let evidence_refs = receipt
        .evidence_refs
        .iter()
        .map(|value| projected_content_ref("evidence_refs", value, staged))
        .collect::<Result<Vec<_>>>()?;
    Ok(ProjectedHarborRefs {
        request_ref: projected_content_ref("runner_exchange_request_ref", request_ref, staged)?,
        result_ref: projected_content_ref("runner_exchange_result_ref", result_ref, staged)?,
        failure_detail_ref: projected_optional_content_ref(
            "failure_detail_ref",
            receipt.failure_detail_ref.as_ref(),
            staged,
        )?,
        grader_receipt_ref: projected_optional_content_ref(
            "grader_receipt_ref",
            receipt.grader_receipt_ref.as_ref(),
            staged,
        )?,
        transcript_ref: projected_optional_content_ref(
            "transcript_ref",
            receipt.transcript_ref.as_ref(),
            staged,
        )?,
        evidence_refs,
    })
}

fn normalized_ref_digest(field: &str, value: &str) -> Result<String> {
    if let Some(hex) = value.strip_prefix("cas://sha256/") {
        if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("stored {field} has an invalid CAS digest");
        }
        return Ok(hex.to_ascii_lowercase());
    }
    content_ref_parts(field, value).map(|(hex, _)| hex)
}

fn same_ref_identity(field: &str, left: &str, right: &str) -> Result<bool> {
    Ok(normalized_ref_digest(field, left)? == normalized_ref_digest(field, right)?)
}

fn normalize_receipt_identity(value: &Value) -> Result<Value> {
    let mut value = value.clone();
    let object = value
        .as_object_mut()
        .context("census receipt identity must be a JSON object")?;
    for field in [
        "runner_exchange_request_ref",
        "runner_exchange_result_ref",
        "failure_detail_ref",
        "grader_receipt_ref",
        "transcript_ref",
    ] {
        if let Some(raw) = object.get(field).and_then(Value::as_str) {
            object.insert(
                field.to_string(),
                Value::String(format!(
                    "cas://sha256/{}",
                    normalized_ref_digest(field, raw)?
                )),
            );
        }
    }
    if let Some(refs) = object
        .get_mut("evidence_refs")
        .and_then(Value::as_array_mut)
    {
        for raw in refs.iter_mut() {
            let digest = raw
                .as_str()
                .with_context(|| "census receipt evidence_refs must contain strings")
                .and_then(|value| normalized_ref_digest("evidence_refs", value))?;
            *raw = Value::String(format!("cas://sha256/{digest}"));
        }
    }
    Ok(value)
}

fn canonical_stage_manifest_digest(root: &Path) -> Result<String> {
    let path = root.join("stage-manifest.json");
    let value: Value = serde_json::from_slice(
        &std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?,
    )
    .with_context(|| format!("parsing {}", path.display()))?;
    canonical_json_sha256(&value, "stage manifest")
}

fn staged_identity_matches(field: &str, staged: Option<&Value>, receipt: Option<&Value>) -> bool {
    let staged = staged.filter(|value| !value.is_null());
    let receipt = receipt.filter(|value| !value.is_null());
    if field.ends_with("_digest") || matches!(field, "row_id" | "cohort_id" | "baseline_id") {
        return match (
            staged.and_then(Value::as_str),
            receipt.and_then(Value::as_str),
        ) {
            (Some(left), Some(right)) => {
                left.strip_prefix("sha256:").unwrap_or(left)
                    == right.strip_prefix("sha256:").unwrap_or(right)
            }
            _ => staged == receipt,
        };
    }
    staged == receipt
}

fn validate_staged_receipt_identity(root: &Path, receipt: &CanonicalTaskReceipt) -> Result<()> {
    let path = root.join("stage-manifest.json");
    let stage: Value = serde_json::from_slice(
        &std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?,
    )
    .with_context(|| format!("parsing {}", path.display()))?;
    let cells = stage
        .get("cells")
        .and_then(Value::as_object)
        .context("stage manifest is missing immutable cells")?;
    let cell = cells
        .get(&receipt.cell_id)
        .and_then(Value::as_object)
        .with_context(|| format!("stage manifest has no cell {:?}", receipt.cell_id))?;
    let summary = cell
        .get("summary")
        .and_then(Value::as_object)
        .context("stage manifest cell is missing summary")?;
    let receipt_value = serde_json::to_value(receipt).context("serializing receipt identity")?;
    for field in [
        "cell_id",
        "cell_run_id",
        "cell_kind",
        "harness",
        "harness_version",
        "composition",
        "model_requested",
        "effort_requested",
        "provider_route_resolved",
        "provider_effort_resolved",
        "default_resolution_source",
        "effort_source",
        "row_id",
        "cohort_id",
        "baseline_id",
        "profile_digest",
        "task_set_digest",
        "task_set_size",
        "retry_policy_digest",
        "agent_kwargs_base_digest",
        "agent_kwargs_digest",
        "agent_allowed_hosts_digest",
        "composition_digest",
        "adapter_digest",
        "mcp_digest",
        "tool_manifest_digest",
        "network_mode",
        "transport_network_mode",
        "network_enforcement",
        "task_network_enforcement",
    ] {
        if !staged_identity_matches(field, summary.get(field), receipt_value.get(field)) {
            bail!("census receipt {field} does not match immutable stage cell");
        }
    }
    let tasks = cell
        .get("tasks")
        .and_then(Value::as_array)
        .context("stage manifest cell is missing tasks")?;
    if tasks.len() != receipt.task_set_size as usize {
        bail!("census receipt task_set_size does not match immutable stage task set");
    }
    let task = tasks
        .iter()
        .find(|value| {
            value.get("task_id").and_then(Value::as_str) == Some(receipt.task_id.as_str())
        })
        .context("stage manifest cell has no receipt task")?;
    for field in [
        "task_id",
        "task_digest",
        "dockerfile_digest",
        "gateway_digest",
        "gateway_dockerfile_digest",
        "compose_digest",
        "comparison_task_digest",
        "source_cluster",
        "context_manifest_digest",
        "context_pack_digest",
        "context_digest",
        "skill_digest",
        "grader_digest",
    ] {
        if field == "grader_digest" && receipt.grader_digest.is_none() {
            continue;
        }
        if !staged_identity_matches(field, task.get(field), receipt_value.get(field)) {
            bail!("census receipt {field} does not match immutable stage task");
        }
    }
    Ok(())
}
#[derive(Debug, Clone)]
pub(crate) struct PreparedHarborTrial {
    report_path: PathBuf,
    stage_manifest_digest: String,
}

/// Typed Harbor inputs for the legacy projection of one canonical attempt.
pub(crate) struct HarborTrialProjection<'a> {
    request: &'a RunnerExchangeRequest,
    result: &'a RunnerExchangeResult,
    receipt: &'a CanonicalTaskReceipt,
    trial: &'a Value,
    prevalidated: Option<&'a PreparedHarborTrial>,
}

impl<'a> HarborTrialProjection<'a> {
    pub(crate) fn new(
        request: &'a RunnerExchangeRequest,
        result: &'a RunnerExchangeResult,
        receipt: &'a CanonicalTaskReceipt,
        trial: &'a Value,
        prevalidated: Option<&'a PreparedHarborTrial>,
    ) -> Self {
        Self {
            request,
            result,
            receipt,
            trial,
            prevalidated,
        }
    }
}

pub(crate) fn prevalidate_harbor_trial(
    root: &Path,
    receipt: &CanonicalTaskReceipt,
) -> Result<PreparedHarborTrial> {
    let stage_manifest_digest = canonical_stage_manifest_digest(root)?;
    if receipt.stage_manifest_digest != stage_manifest_digest {
        anyhow::bail!("census receipt stage_manifest_digest identity does not match canonical stage-manifest.json");
    }
    validate_staged_receipt_identity(root, receipt)?;
    let report_ref = receipt
        .evidence_refs
        .first()
        .context("census receipt is missing its Harbor trial evidence reference")?;
    let report_path = content_ref_path(root, "run_report_path", report_ref)?;
    Ok(PreparedHarborTrial {
        report_path,
        stage_manifest_digest,
    })
}

fn persisted_harbor_trial(
    db_path: &Path,
    receipt: &CanonicalTaskReceipt,
    stage_manifest_digest: &str,
    exchange_record_id: i64,
    projected: &ProjectedHarborRefs,
) -> PersistedHarborTrial {
    PersistedHarborTrial {
        schema_version: RUN_STORE_SCHEMA,
        db: db_path.display().to_string(),
        run_id: receipt.cell_run_id.clone(),
        crucible_run_id: receipt.crucible_run_id.clone(),
        cell_id: receipt.cell_id.clone(),
        cell_run_id: receipt.cell_run_id.clone(),
        task_set_digest: receipt.task_set_digest.clone(),
        task_set_size: receipt.task_set_size,
        retry_policy_digest: receipt.retry_policy_digest.clone(),
        comparison_task_digest: receipt.comparison_task_digest.clone(),
        agent_kwargs_base_digest: receipt.agent_kwargs_base_digest.clone(),
        trial_id: receipt.trial_id.clone(),
        receipt_id: format!("{}:{}", receipt.campaign_id, receipt.trial_id),
        exchange_record_id,
        trial_status: receipt.trial_status.clone(),
        failure_class: receipt.failure_class.clone(),
        failure_detail_ref: projected.failure_detail_ref.clone(),
        failure_stage: receipt.failure_stage.clone(),
        failure_code: receipt.failure_code.clone(),
        request_ref: projected.request_ref.clone(),
        result_ref: projected.result_ref.clone(),
        stage_manifest_digest: stage_manifest_digest.to_string(),
        grader_receipt_ref: projected.grader_receipt_ref.clone(),
        transcript_ref: projected.transcript_ref.clone(),
        evidence_refs: projected.evidence_refs.clone(),
        row_id: receipt.row_id.clone(),
        cohort_id: receipt.cohort_id.clone(),
        baseline_id: receipt.baseline_id.clone(),
        profile_digest: receipt.profile_digest.clone(),
    }
}
struct CensusRunRecordInsert<'a> {
    receipt_json: &'a str,
    trial_json: &'a str,
    now_ms: i64,
    run_report_path: Option<&'a str>,
    run_report_cas_uri: Option<&'a str>,
    evidence_cas_uri: Option<&'a str>,
    has_reliability: bool,
}

fn ensure_census_run_record(
    tx: &Transaction<'_>,
    request: &RunnerExchangeRequest,
    receipt: &CanonicalTaskReceipt,
    insert: CensusRunRecordInsert<'_>,
) -> Result<bool> {
    let CensusRunRecordInsert {
        receipt_json,
        trial_json,
        now_ms,
        run_report_path,
        run_report_cas_uri,
        evidence_cas_uri,
        has_reliability,
    } = insert;

    let run_exists = tx
        .query_row(
            "SELECT 1 FROM run_records WHERE run_id = ?1",
            params![&receipt.cell_run_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    let model_provider = request
        .candidate
        .model
        .as_ref()
        .map(|model| model.provider.as_str());
    let model_name = request
        .candidate
        .model
        .as_ref()
        .map(|model| model.name.as_str());
    let config_id = harbor_receipt_config_id(receipt);
    if run_exists {
        let matches = tx
            .query_row(
                "SELECT 1 FROM run_records
                 WHERE run_id = ?1
                   AND benchmark_id = ?2
                   AND title = ?1
                   AND runner_kind = 'harbor_task'
                   AND config_id = ?3
                   AND provider IS ?4
                   AND model IS ?5
                   AND harness IS ?6
                   AND (response_model IS ?7 OR response_model IS NULL OR ?7 IS NULL)
                   AND git_sha IS ?8
                   AND repo IS ?9
                   AND cell_id = ?10
                   AND cell_run_id = ?1
                   AND stage_manifest_digest = ?11
                   AND task_set_digest = ?12
                   AND task_set_size = ?13
                   AND retry_policy_digest = ?14
                   AND agent_kwargs_base_digest = ?15
                   AND score_metric = 'hard_pass'",
                params![
                    &receipt.cell_run_id,
                    &receipt.campaign_id,
                    config_id,
                    model_provider,
                    model_name,
                    &receipt.harness,
                    receipt.response_model_attestation.as_deref(),
                    &request.provenance.git_sha,
                    &request.provenance.repo,
                    &receipt.cell_id,
                    &receipt.stage_manifest_digest,
                    &receipt.task_set_digest,
                    receipt.task_set_size as i64,
                    &receipt.retry_policy_digest,
                    &receipt.agent_kwargs_base_digest,
                ],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !matches {
            bail!(
                "census cell_run_id {:?} collides with a different run identity",
                receipt.cell_run_id
            );
        }
        return Ok(true);
    }
    let run_report_path = run_report_path.context("missing census report path")?;
    let output_dir = Path::new(run_report_path)
        .parent()
        .map(|path| path.display().to_string())
        .context("census report path has no parent")?;
    let trial_value: Value = serde_json::from_str(trial_json)?;
    let trial_schema_version = trial_value
        .get("schema_version")
        .and_then(Value::as_str)
        .context("Harbor trial is missing schema_version")?;
    tx.execute(
        "INSERT OR IGNORE INTO invocations (invocation_id, created_at_unix_ms, output_dir,
         run_report_path, report_schema_version, report_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            &request.provenance.invocation_id,
            now_ms,
            output_dir,
            run_report_path,
            trial_schema_version,
            trial_json,
        ],
    )?;
    tx.execute(
        "INSERT INTO run_records (
            run_id, invocation_id, ordinal, benchmark_id, title, runner_kind,
            config_id, provider, model, created_at_unix_ms, output_dir,
            run_report_path, evidence_path, spec_path, score_metric, successes, n, point,
            lower, upper, confidence, score_method, eval_json, harness, tool_allowlist,
            trace_path, trusted, response_model, scoring_id, resource_envelope, git_sha,
            repo, cell_id, cell_run_id, stage_manifest_digest, task_set_digest,
            comparison_task_digest, task_set_size, retry_policy_digest,
            agent_kwargs_base_digest, cell_status
         ) VALUES (?1, ?2, 0, ?3, ?4, 'harbor_task', ?5, ?6, ?7, ?8, ?9,
            ?10, ?11, NULL, 'hard_pass', 0, 0, NULL, 0, 0, 0.95, 'wilson', ?12,
            ?13, '[]', NULL, 0, ?14, '', NULL, ?15, ?16, ?17, ?18, ?19, ?20,
            ?21, ?22, ?23, ?24, ?25)",
        params![
            &receipt.cell_run_id,
            &request.provenance.invocation_id,
            &receipt.campaign_id,
            &receipt.cell_run_id,
            config_id,
            model_provider,
            model_name,
            now_ms,
            output_dir,
            run_report_cas_uri,
            evidence_cas_uri,
            receipt_json,
            &receipt.harness,
            receipt.response_model_attestation.as_deref(),
            &request.provenance.git_sha,
            &request.provenance.repo,
            &receipt.cell_id,
            &receipt.cell_run_id,
            &receipt.stage_manifest_digest,
            &receipt.task_set_digest,
            &receipt.comparison_task_digest,
            receipt.task_set_size as i64,
            &receipt.retry_policy_digest,
            &receipt.agent_kwargs_base_digest,
            if has_reliability {
                "invalid"
            } else {
                "incomplete"
            },
        ],
    )?;
    Ok(true)
}

/// Persist one Harbor projection inside the owning storage transaction.
fn persist_harbor_trial_tx(
    tx: &Transaction<'_>,
    staged_artifacts: &[crate::run_store::ledger::ArtifactReference],
    request: &RunnerExchangeRequest,
    result: &RunnerExchangeResult,
    receipt: &CanonicalTaskReceipt,
    trial: &Value,
    prevalidated: Option<&PreparedHarborTrial>,
) -> Result<PersistedHarborTrial> {
    let db_path = Path::new(
        tx.path()
            .context("Harbor projection transaction has no database path")?,
    );
    receipt.validate().context("validating census receipt")?;
    if receipt.task_id != request.task_id {
        anyhow::bail!("census receipt task identity mismatch");
    }
    let projected = projected_harbor_refs(receipt, staged_artifacts)?;
    let now_ms = now_unix_ms()?;
    let receipt_json = serde_json::to_string(receipt).context("serializing census receipt")?;
    let trial_json = serde_json::to_string(trial).context("serializing Harbor trial")?;
    let request_json = canonical_redacted_json(request, "runner exchange request")?;
    let result_json = canonical_redacted_json(result, "runner exchange result")?;
    tx.execute_batch("PRAGMA defer_foreign_keys = ON")?;
    let mut identity_rows = Vec::new();
    let mut identity_statement = tx.prepare(
        "SELECT receipt_json, exchange_record_id, request_ref, result_ref
         FROM harness_census_receipts
         WHERE crucible_run_id = ?1 OR trial_id = ?2
         ORDER BY created_at_unix_ms",
    )?;
    let rows = identity_statement.query_map(
        params![&receipt.crucible_run_id, &receipt.trial_id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        },
    )?;
    for row in rows {
        identity_rows.push(row?);
    }
    drop(identity_statement);
    if let Some((existing_json, exchange_record_id, existing_request_ref, existing_result_ref)) =
        identity_rows.into_iter().next()
    {
        let existing_receipt: CanonicalTaskReceipt =
            serde_json::from_str(&existing_json).context("parsing existing census receipt")?;
        let existing_value = normalize_receipt_identity(&serde_json::to_value(&existing_receipt)?)?;
        let receipt_value = normalize_receipt_identity(&serde_json::to_value(receipt)?)?;
        if existing_value == receipt_value
            && same_ref_identity(
                "runner_exchange_request_ref",
                &existing_request_ref,
                &projected.request_ref,
            )?
            && same_ref_identity(
                "runner_exchange_result_ref",
                &existing_result_ref,
                &projected.result_ref,
            )?
        {
            return Ok(persisted_harbor_trial(
                db_path,
                receipt,
                &receipt.stage_manifest_digest,
                exchange_record_id,
                &projected,
            ));
        }
        bail!(
            "census run/trial identity {:?}/{:?} conflicts with immutable content",
            receipt.crucible_run_id,
            receipt.trial_id
        );
    }
    let prevalidated =
        prevalidated.context("new Harbor projection requires prevalidated source artifacts")?;

    let mut existing = Vec::new();
    let mut statement = tx.prepare(
        "SELECT receipt_json FROM harness_census_receipts WHERE cell_run_id = ?1 ORDER BY task_id",
    )?;
    let rows = statement.query_map(params![&receipt.cell_run_id], |row| row.get::<_, String>(0))?;
    for row in rows {
        existing.push(
            serde_json::from_str::<CanonicalTaskReceipt>(&row?)
                .context("parsing existing census cell receipt")?,
        );
    }
    drop(statement);
    if let Some(first) = existing.first() {
        if first.tool_manifest_digest != receipt.tool_manifest_digest {
            anyhow::bail!("census cell identity drift in tool_manifest_digest");
        }
        for (field, expected, actual) in [
            ("cell_id", &first.cell_id, &receipt.cell_id),
            ("cell_run_id", &first.cell_run_id, &receipt.cell_run_id),
            ("campaign_id", &first.campaign_id, &receipt.campaign_id),
            ("cell_kind", &first.cell_kind, &receipt.cell_kind),
            (
                "stage_manifest_digest",
                &first.stage_manifest_digest,
                &receipt.stage_manifest_digest,
            ),
            (
                "task_set_digest",
                &first.task_set_digest,
                &receipt.task_set_digest,
            ),
            (
                "retry_policy_digest",
                &first.retry_policy_digest,
                &receipt.retry_policy_digest,
            ),
            (
                "agent_kwargs_base_digest",
                &first.agent_kwargs_base_digest,
                &receipt.agent_kwargs_base_digest,
            ),
            (
                "agent_kwargs_digest",
                &first.agent_kwargs_digest,
                &receipt.agent_kwargs_digest,
            ),
            (
                "agent_allowed_hosts_digest",
                &first.agent_allowed_hosts_digest,
                &receipt.agent_allowed_hosts_digest,
            ),
            ("composition", &first.composition, &receipt.composition),
            (
                "composition_digest",
                &first.composition_digest,
                &receipt.composition_digest,
            ),
            (
                "profile_digest",
                &first.profile_digest,
                &receipt.profile_digest,
            ),
            ("harness", &first.harness, &receipt.harness),
            (
                "harness_version",
                &first.harness_version,
                &receipt.harness_version,
            ),
            (
                "adapter_digest",
                &first.adapter_digest,
                &receipt.adapter_digest,
            ),
            ("skill_digest", &first.skill_digest, &receipt.skill_digest),
            ("mcp_digest", &first.mcp_digest, &receipt.mcp_digest),
            ("network_mode", &first.network_mode, &receipt.network_mode),
            (
                "transport_network_mode",
                &first.transport_network_mode,
                &receipt.transport_network_mode,
            ),
            (
                "network_enforcement",
                &first.network_enforcement,
                &receipt.network_enforcement,
            ),
            (
                "task_network_enforcement",
                &first.task_network_enforcement,
                &receipt.task_network_enforcement,
            ),
            (
                "dockerfile_digest",
                &first.dockerfile_digest,
                &receipt.dockerfile_digest,
            ),
            (
                "gateway_digest",
                &first.gateway_digest,
                &receipt.gateway_digest,
            ),
            (
                "gateway_dockerfile_digest",
                &first.gateway_dockerfile_digest,
                &receipt.gateway_dockerfile_digest,
            ),
            (
                "compose_digest",
                &first.compose_digest,
                &receipt.compose_digest,
            ),
        ] {
            if expected != actual {
                anyhow::bail!("census cell identity drift in {field}");
            }
        }
        for (field, expected, actual) in [
            ("row_id", &first.row_id, &receipt.row_id),
            ("cohort_id", &first.cohort_id, &receipt.cohort_id),
            ("baseline_id", &first.baseline_id, &receipt.baseline_id),
            (
                "model_requested",
                &first.model_requested,
                &receipt.model_requested,
            ),
            (
                "provider_route_resolved",
                &first.provider_route_resolved,
                &receipt.provider_route_resolved,
            ),
            (
                "effort_requested",
                &first.effort_requested,
                &receipt.effort_requested,
            ),
            (
                "provider_effort_resolved",
                &first.provider_effort_resolved,
                &receipt.provider_effort_resolved,
            ),
            (
                "composition_requested",
                &first.composition_requested,
                &receipt.composition_requested,
            ),
            (
                "system_identity",
                &first.system_identity,
                &receipt.system_identity,
            ),
            (
                "default_resolution_source",
                &first.default_resolution_source,
                &receipt.default_resolution_source,
            ),
            (
                "effort_source",
                &first.effort_source,
                &receipt.effort_source,
            ),
        ] {
            if expected != actual {
                anyhow::bail!("census cell identity drift in {field}");
            }
        }
        if first.task_set_size != receipt.task_set_size {
            anyhow::bail!("census cell task_set_size drift");
        }
    }
    if existing.iter().any(|item| item.task_id == receipt.task_id) {
        anyhow::bail!(
            "duplicate census cell task {:?} has a different receipt identity",
            receipt.task_id
        );
    }
    let expected_size = usize::try_from(receipt.task_set_size)
        .context("census task_set_size exceeds platform limits")?;
    if existing.len() >= expected_size {
        anyhow::bail!("census cell task set is overfull");
    }
    let mut task_pairs = existing
        .iter()
        .map(|item| (item.task_id.clone(), item.comparison_task_digest.clone()))
        .collect::<Vec<_>>();
    task_pairs.push((
        receipt.task_id.clone(),
        receipt.comparison_task_digest.clone(),
    ));
    if task_pairs.len() == expected_size
        && crate::runner_exchange::canonical_task_set_digest(&task_pairs)?
            != receipt.task_set_digest
    {
        anyhow::bail!("census task_set_digest does not match comparison task identities");
    }
    let is_reliability_failure = receipt.trial_status == "reliability_failure";
    let has_reliability = is_reliability_failure
        || existing
            .iter()
            .any(|item| item.trial_status == "reliability_failure");
    let report_path = &prevalidated.report_path;
    let (run_report_path, run_report_cas_uri, evidence_cas_uri) = (
        Some(report_path.display().to_string()),
        projected.evidence_refs.first().cloned(),
        Some(projected.result_ref.clone()),
    );
    let census_run_exists = ensure_census_run_record(
        tx,
        request,
        receipt,
        CensusRunRecordInsert {
            receipt_json: &receipt_json,
            trial_json: &trial_json,
            now_ms,
            run_report_path: run_report_path.as_deref(),
            run_report_cas_uri: run_report_cas_uri.as_deref(),
            evidence_cas_uri: evidence_cas_uri.as_deref(),
            has_reliability,
        },
    )?;
    let exchange_record_id = insert_runner_exchange_record(
        tx,
        request,
        result,
        (&request_json, &result_json),
        now_ms,
        (
            receipt.composition_requested.as_deref(),
            receipt.effort_requested.as_deref(),
        ),
        Some(receipt),
    )?;
    tx.execute(
        "INSERT INTO harness_census_receipts (crucible_run_id, trial_id, campaign_id, cell_id,
         cell_run_id, task_id, task_digest, comparison_task_digest, task_set_digest, task_set_size,
         retry_policy_digest, agent_kwargs_base_digest, exchange_record_id, request_ref, result_ref,
         receipt_json, created_at_unix_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
         ?12, ?13, ?14, ?15, ?16, ?17)",
        params![
            &receipt.crucible_run_id,
            &receipt.trial_id,
            &receipt.campaign_id,
            &receipt.cell_id,
            &receipt.cell_run_id,
            &receipt.task_id,
            &receipt.task_digest,
            &receipt.comparison_task_digest,
            &receipt.task_set_digest,
            receipt.task_set_size as i64,
            &receipt.retry_policy_digest,
            &receipt.agent_kwargs_base_digest,
            exchange_record_id,
            &projected.request_ref,
            &projected.result_ref,
            &receipt_json,
            now_ms,
        ],
    )?;
    let (passed, reward, reward_breakdown, verifier_summary) = if is_reliability_failure {
        (0, 0.0, serde_json::Value::Null, None)
    } else {
        let reward = receipt
            .task_points
            .context("quality receipt is missing validated task_points")?;
        let reward_breakdown = trial
            .pointer("/verifier_result/rewards")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({"reward": reward}));
        let verifier_summary = trial
            .pointer("/verifier_result/test_stdout")
            .and_then(Value::as_str)
            .map(str::to_owned);
        (
            i64::from(receipt.hard_pass == Some(true)),
            reward,
            reward_breakdown,
            verifier_summary,
        )
    };
    let reliability_failure_json = is_reliability_failure
        .then(|| {
            serde_json::to_string(&serde_json::json!({
                "class": receipt.failure_class,
                "stage": receipt.failure_stage,
                "code": receipt.failure_code,
                "detail_ref": receipt.failure_detail_ref,
            }))
        })
        .transpose()?;
    tx.execute(
        "INSERT INTO harbor_task_results (run_id, task_id, task_digest, comparison_task_digest, passed, reward,
         reward_breakdown_json, agent_name, harbor_task_ref, latency_ms, verifier_summary,
         artifacts_json, quality_eligible, reliability_failure_json, evidence_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            &receipt.cell_run_id,
            &receipt.task_id,
            &receipt.task_digest,
            &receipt.comparison_task_digest,
            passed,
            reward,
            serde_json::to_string(&reward_breakdown)?,
            &receipt.harness,
            &receipt.task_id,
            receipt.worker_wall_ms.map(|value| value as i64),
            verifier_summary,
            serde_json::to_string(&projected.evidence_refs)?,
            i64::from(!is_reliability_failure),
            reliability_failure_json,
            &trial_json,
        ],
    )?;
    let mut all_receipts = existing;
    all_receipts.push(receipt.clone());
    let complete_digest = (all_receipts.len() == expected_size)
        .then(|| {
            crate::runner_exchange::canonical_task_set_digest(
                &all_receipts
                    .iter()
                    .map(|item| (item.task_id.clone(), item.comparison_task_digest.clone()))
                    .collect::<Vec<_>>(),
            )
        })
        .transpose()?;
    if let Some(actual) = complete_digest.as_deref() {
        if actual != receipt.task_set_digest {
            anyhow::bail!("census task_set_digest mismatch");
        }
    }
    let complete = !has_reliability
        && all_receipts.len() == expected_size
        && all_receipts
            .iter()
            .all(|item| item.trial_status != "reliability_failure")
        && complete_digest.as_deref() == Some(receipt.task_set_digest.as_str());
    let cell_status = if has_reliability {
        "invalid"
    } else if complete {
        "complete"
    } else {
        "incomplete"
    };
    if census_run_exists {
        let (n, successes, point_sum): (i64, i64, f64) = tx.query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN passed != 0 THEN 1 ELSE 0 END), 0), COALESCE(SUM(reward), 0.0) FROM harbor_task_results WHERE run_id = ?1 AND quality_eligible != 0", 
            params![&receipt.cell_run_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)) )?;
        let successes_u64 = u64::try_from(successes).unwrap_or(0);
        let n_u64 = u64::try_from(n).unwrap_or(0);
        let point = (n_u64 > 0).then(|| point_sum / n_u64 as f64);
        let (lower, upper) = crucible_core::wilson_interval(successes_u64, n_u64, 1.96);
        tx.execute(
            "UPDATE run_records SET successes = ?1, n = ?2, point = ?3, lower = ?4, upper = ?5,
             trusted = ?6, cell_status = ?7 WHERE run_id = ?8",
            params![
                successes,
                n,
                point,
                lower,
                upper,
                i64::from(complete),
                cell_status,
                &receipt.cell_run_id
            ],
        )?;
    }
    Ok(persisted_harbor_trial(
        db_path,
        receipt,
        &prevalidated.stage_manifest_digest,
        exchange_record_id,
        &projected,
    ))
}

/// Finalize canonical Harbor data and project its compatibility rows atomically.
pub(crate) fn finalize_and_project_harbor(
    db_path: &Path,
    registration: &AttemptRegistration,
    outcome: &TerminalOutcome,
    source_root: &Path,
    projection: HarborTrialProjection<'_>,
) -> Result<(ledger::FinalizedAttempt, PersistedHarborTrial)> {
    let mut persisted = None;
    let finalized =
        ledger::finalize_attempt_with(db_path, registration, outcome, source_root, |tx| {
            let artifacts =
                ledger::query_artifact_references(tx, &registration.identity.attempt_id)?;
            persisted = Some(persist_harbor_trial_tx(
                tx,
                &artifacts,
                projection.request,
                projection.result,
                projection.receipt,
                projection.trial,
                projection.prevalidated,
            )?);
            Ok(())
        })?;
    Ok((
        finalized,
        persisted.context("Harbor projection produced no receipt")?,
    ))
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

/// Upsert a judge's calibration measurement into the standing `judge_licences`
/// ledger, keyed by [`JudgeLicenceInsert::licence_key`] (backlog 029): a
/// judge's unlock state becomes queryable across runs — [`judge_licence_status`]
/// answers "is this judge (this model, this prompt, this rubric set)
/// currently licensed" without recomputing calibration from scratch — rather
/// than being recomputed per run and discarded. The `WHERE` guard only
/// applies an update when this measurement is at least as new as the stored
/// one, so replaying an older run's evidence cannot clobber a newer
/// measurement under the same key.
fn upsert_judge_licence(
    tx: &rusqlite::Transaction<'_>,
    licence: &JudgeLicenceInsert,
    run_id: &str,
    now_ms: i64,
) -> Result<()> {
    tx.execute(
        "INSERT INTO judge_licences (
            licence_key, judge_model, unlocked, n, agreement, cohen_kappa,
            false_positive_rate, false_negative_rate, unlock_threshold,
            self_evaluation_bias_risk, generator_id, run_id,
            updated_at_unix_ms, calibration_json
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
        ON CONFLICT(licence_key) DO UPDATE SET
            judge_model = excluded.judge_model,
            unlocked = excluded.unlocked,
            n = excluded.n,
            agreement = excluded.agreement,
            cohen_kappa = excluded.cohen_kappa,
            false_positive_rate = excluded.false_positive_rate,
            false_negative_rate = excluded.false_negative_rate,
            unlock_threshold = excluded.unlock_threshold,
            self_evaluation_bias_risk = excluded.self_evaluation_bias_risk,
            generator_id = excluded.generator_id,
            run_id = excluded.run_id,
            updated_at_unix_ms = excluded.updated_at_unix_ms,
            calibration_json = excluded.calibration_json
        WHERE excluded.updated_at_unix_ms >= judge_licences.updated_at_unix_ms",
        params![
            licence.licence_key,
            licence.judge_model,
            licence.unlocked,
            to_i64(licence.n)?,
            licence.agreement,
            licence.cohen_kappa,
            licence.false_positive_rate,
            licence.false_negative_rate,
            licence.unlock_threshold,
            licence.self_evaluation_bias_risk,
            licence.generator_id,
            run_id,
            now_ms,
            licence.calibration_json,
        ],
    )
    .with_context(|| format!("upserting judge licence {}", licence.licence_key))?;
    Ok(())
}

struct MaterializeInput<'a> {
    eval: &'a EvalReport,
    metadata: &'a EvidenceMetadata,
    run_id: &'a str,
    runner_kind: &'a str,
    config_id: &'a str,
    now_ms: i64,
    output_dir: &'a str,
    run_report_path: &'a str,
}

fn materialize_run_record(input: &MaterializeInput<'_>) -> Result<(RunRecord, EvaluationCard)> {
    let timestamp = format_rfc3339_ms(input.now_ms)?;
    let evaluation_card = EvaluationCard {
        schema_version: EVALUATION_CARD_SCHEMA.to_string(),
        provenance: Provenance {
            model: provenance_model(input.metadata),
            model_version: provenance_model_version(input.metadata).unwrap_or_default(),
            seed_count: 1,
            temperature: provenance_temperature(input.metadata),
            prompt_hash: combined_hash(
                input
                    .metadata
                    .prompt_tasks
                    .iter()
                    .filter_map(|task| task.prompt_hash.as_deref())
                    .collect(),
            ),
            rubric_hash: combined_hash(
                input
                    .metadata
                    .prompt_tasks
                    .iter()
                    .filter_map(|task| task.rubric_hash.as_deref())
                    .collect(),
            ),
            fixture_refs: declared_fixture_refs(input.metadata.spec_path.as_deref())?,
        },
        cost_usd: input
            .metadata
            .prompt_tasks
            .iter()
            .filter_map(|task| task.cost_usd)
            .sum(),
        timestamp,
    };

    let run_record = RunRecord {
        schema_version: RUN_RECORD_SCHEMA.to_string(),
        run_id: input.run_id.to_string(),
        benchmark_id: input.eval.id.clone(),
        config_id: input.config_id.to_string(),
        runner_kind: input.runner_kind.to_string(),
        output_dir: input.output_dir.to_string(),
        run_report: input.run_report_path.to_string(),
        evidence_path: input.metadata.evidence_path.clone(),
        spec_path: input.metadata.spec_path.clone(),
        trace_path: input.metadata.trace_path.clone(),
        artifacts: input.eval.artifacts.clone(),
        score: RunScore {
            metric: input.eval.score.metric.to_string(),
            successes: input.eval.score.successes,
            n: input.eval.score.n,
            point: input.eval.score.point,
            lower: input.eval.score.lower,
            upper: input.eval.score.upper,
            confidence: input.eval.score.confidence,
            method: input.eval.score.method.to_string(),
        },
        evaluation_card: evaluation_card.clone(),
    };
    Ok((run_record, evaluation_card))
}

fn normalized_definition(
    eval: &EvalReport,
    report_schema_version: &str,
    metadata: &EvidenceMetadata,
    source_repo: Option<&str>,
    source_revision: Option<&str>,
) -> NormalizedDefinition {
    let spec = metadata
        .spec_path
        .as_deref()
        .and_then(|path| read_json_artifact(Path::new(path)).ok());
    let schema_version = spec
        .as_ref()
        .and_then(|value| value.get("schema_version"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| Some(report_schema_version.to_string()));
    NormalizedDefinition {
        eval_id: eval.id.clone(),
        schema_version,
        definition: serde_json::json!({
            "eval_id": eval.id,
            "title": eval.title,
            "report_schema_version": report_schema_version,
            "spec": spec,
        }),
        source_repo: source_repo.map(str::to_string),
        source_revision: source_revision.map(str::to_string),
    }
}

fn normalized_treatment(
    metadata: &EvidenceMetadata,
    runner_kind: &str,
    config_id: &str,
) -> RequestedTreatment {
    let model_name = metadata.model.clone().or_else(|| {
        metadata
            .prompt_tasks
            .first()
            .and_then(|task| task.requested_model.clone())
    });
    let requested = serde_json::json!({
        "runner_kind": runner_kind,
        "config_id": config_id,
        "model_provider": metadata.provider,
        "model_name": model_name,
        "harness_name": metadata.harness,
        "harness_version": metadata.harbor_version,
        "reasoning_effort": metadata.harbor_reasoning_effort,
        "composition": metadata.harbor_composition,
        "temperature": metadata.temperature,
        "max_output_units": metadata.max_output_units,
        "tool_allowlist": metadata
            .tool_allowlist
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok()),
        "resource_envelope": metadata
            .resource_envelope
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok()),
    });
    RequestedTreatment {
        model_provider: metadata.provider.clone(),
        model_name,
        reasoning_effort: metadata.harbor_reasoning_effort.clone(),
        harness_name: metadata.harness.clone(),
        harness_version: metadata.harbor_version.clone(),
        composition: metadata.harbor_composition.clone(),
        requested,
    }
}

fn normalized_reliability_failure(metadata: &EvidenceMetadata) -> Option<(String, String, bool)> {
    if let Some(failure) = metadata.reliability_failure.as_ref() {
        return Some((
            failure.class.clone(),
            failure.code.clone(),
            failure.retryable,
        ));
    }
    metadata
        .harbor_tasks
        .iter()
        .find(|task| !task.quality_eligible)
        .map(|task| {
            let value = task
                .reliability_failure_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
            let code = value
                .as_ref()
                .and_then(|value| value.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("reliability_failure");
            let policy = crucible_core::harbor_reliability_policy(code);
            (
                value
                    .as_ref()
                    .and_then(|value| value.get("class"))
                    .and_then(Value::as_str)
                    .or_else(|| policy.map(|policy| policy.class))
                    .unwrap_or("reliability")
                    .to_string(),
                code.to_string(),
                value
                    .as_ref()
                    .and_then(|value| value.get("retryable"))
                    .and_then(Value::as_bool)
                    .or_else(|| policy.map(|policy| policy.retryable))
                    .unwrap_or(false),
            )
        })
}

fn sum_optional_u64(values: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    let mut total = None;
    for value in values.flatten() {
        total = Some(total.unwrap_or(0u64).saturating_add(value));
    }
    total
}

fn sum_optional_f64(values: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    let mut total = None;
    for value in values.flatten() {
        total = Some(total.unwrap_or(0.0) + value);
    }
    total
}

/// Normalize an explicit legacy report import into the same typed classifier
/// ordinary execution uses directly.
fn normalized_terminal_outcome(eval: &EvalReport, metadata: &EvidenceMetadata) -> TerminalOutcome {
    let reliability = normalized_reliability_failure(metadata);
    let observed_model_name = match metadata.runner_kind.as_deref() {
        Some("prompt_benchmark") | Some("agentic_judge") => provenance_model_version(metadata),
        _ => metadata.model.clone(),
    };
    let judge_calibration_status =
        (metadata.runner_kind.as_deref() == Some("agentic_judge")).then(|| {
            match metadata.judge_licence.as_ref() {
                Some(licence) if licence.unlocked => "unlocked",
                Some(_) => "locked",
                None => "missing",
            }
            .to_string()
        });
    let decision = metadata
        .spec_path
        .as_ref()
        .and_then(|path| read_json_artifact(Path::new(path)).ok())
        .and_then(|spec| {
            spec.get("decision")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let input_total = sum_optional_u64(metadata.prompt_tasks.iter().map(|task| task.input_units));
    let output_total = sum_optional_u64(metadata.prompt_tasks.iter().map(|task| task.output_units));
    ordinary_terminal_outcome(OrdinaryTerminalInput {
        eval,
        reliability,
        allowed_for_quality: metadata.trusted,
        observed_model_provider: metadata.provider.clone(),
        observed_model_name,
        observed_reasoning_effort: metadata.harbor_reasoning_effort.clone(),
        observed_harness_name: metadata.harness.clone(),
        observed_harness_version: metadata.harbor_version.clone(),
        observed_composition: metadata.harbor_composition.clone(),
        judge_calibration_status,
        usage: UsageFields {
            input_tokens: input_total,
            output_tokens: output_total,
            cost_usd: sum_optional_f64(metadata.prompt_tasks.iter().map(|task| task.cost_usd)),
            latency_ms: sum_optional_u64(
                metadata
                    .prompt_tasks
                    .iter()
                    .map(|task| task.latency_ms)
                    .chain(metadata.harbor_tasks.iter().map(|task| task.latency_ms)),
            ),
            ..UsageFields::default()
        },
        decision,
    })
}

fn extract_metadata(eval: &EvalReport) -> Result<EvidenceMetadata> {
    let mut metadata = EvidenceMetadata::default();
    for artifact in &eval.artifacts {
        if artifact.ends_with(".json") {
            let path = Path::new(artifact);
            let value = read_json_artifact(path)?;
            if value["schema_version"] == "crucible.prompt_run_evidence.v1" {
                merge_prompt_metadata(&mut metadata, artifact, &value, "prompt")?;
            } else if value["schema_version"] == "crucible.agentic_judge_evidence.v1" {
                merge_prompt_metadata(&mut metadata, artifact, &value, "judge")?;
            } else if value["schema_version"] == "crucible.spec_run_evidence.v1" {
                merge_spec_metadata(&mut metadata, artifact, &value)?;
            } else if value["schema_version"] == "crucible.harbor_run_evidence.v1" {
                merge_harbor_metadata(&mut metadata, artifact, &value);
            } else if value["schema_version"] == TRACE_SCHEMA {
                metadata.trace_path = Some(artifact.to_string());
            }
        }
    }
    Ok(metadata)
}

/// Shared metadata/task extraction for prompt-shaped evidence: the built-in
/// prompt benchmark runner (`config_prefix = "prompt"`) and the agentic judge
/// runner (`config_prefix = "judge"`, backlog 012). Both write the identical
/// `{runner, provider, model, temperature, system_prompt_hash, tasks[...]}`
/// shape; the prefix only keeps their `config_id` namespaces from colliding
/// when both target the same provider/model.
fn merge_prompt_metadata(
    metadata: &mut EvidenceMetadata,
    artifact: &str,
    value: &Value,
    config_prefix: &str,
) -> Result<()> {
    metadata.runner_kind = value
        .get("runner")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.runner_kind.take());
    metadata.provider = value
        .get("provider")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.provider.take());
    metadata.model = value
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.model.take());
    metadata.spec_path = value
        .get("spec")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.spec_path.take());
    metadata.temperature = value
        .get("temperature")
        .and_then(Value::as_f64)
        .or(metadata.temperature.take());
    metadata.max_output_units = value
        .get("max_output_units")
        .and_then(Value::as_u64)
        .or(metadata.max_output_units.take());
    metadata.harness = value
        .get("harness")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.harness.take());
    metadata.tool_allowlist = value
        .get("tool_allowlist")
        .and_then(Value::as_array)
        .filter(|tools| !tools.is_empty())
        .map(|tools| serde_json::to_string(tools).unwrap_or_default())
        .or(metadata.tool_allowlist.take());
    metadata.evidence_path = Some(artifact.to_string());

    if config_prefix == "judge" {
        metadata.judge_licence = judge_licence_from_evidence(value);
        // Backlog 971: the calibration gate is structural, not a note string.
        // `None` (no calibration measured at all) is untrusted, the same
        // "locked/unlicensed until measured" default `judge_licence_key`
        // uses — an unmeasured judge is diagnostic, not licensed.
        metadata.trusted = metadata
            .judge_licence
            .as_ref()
            .is_some_and(|licence| licence.unlocked);
    }

    let provider = metadata.provider.as_deref().unwrap_or("provider");
    let model = metadata.model.as_deref().unwrap_or("model");
    let temperature = metadata
        .temperature
        .map(|value| value.to_string())
        .unwrap_or_else(|| "default".to_string());
    let max_output_units = metadata
        .max_output_units
        .map(|value| value.to_string())
        .unwrap_or_else(|| "default".to_string());
    let system_prompt_hash = value
        .get("system_prompt_hash")
        .and_then(Value::as_str)
        .unwrap_or("prompt");

    let tasks = value
        .get("tasks")
        .and_then(Value::as_array)
        .with_context(|| format!("{artifact} is prompt evidence without a tasks array"))?;

    // Backlog 973: fold grader/scoring-method identity into config identity
    // when evidence carries rubric hashes. Legacy evidence without that field
    // keeps its historical config-id shape.
    let mut rubric_hashes: Vec<&str> = tasks
        .iter()
        .filter_map(|task| task.get("rubric_hash").and_then(Value::as_str))
        .collect();
    rubric_hashes.sort_unstable();
    let scoring_id = if rubric_hashes.is_empty() {
        String::new()
    } else {
        stable_hash_bytes(rubric_hashes.iter().map(|hash| hash.as_bytes()))
    };
    metadata.scoring_id = scoring_id.clone();

    let mut config_id = format!(
        "{config_prefix}:{provider}:{model}:temp={temperature}:max={max_output_units}:prompt={system_prompt_hash}"
    );
    if !scoring_id.is_empty() {
        config_id.push_str(&format!(":scoring={scoring_id}"));
    }
    // Additive suffixes only — harness/tool metadata remains opt-in, and
    // evidence without a rubric hash retains its pre-scoring identity.
    if let Some(harness) = &metadata.harness {
        config_id.push_str(&format!(":harness={harness}"));
    }
    if let Some(tool_allowlist) = &metadata.tool_allowlist {
        config_id.push_str(&format!(":tools={tool_allowlist}"));
    }
    metadata.config_id = Some(config_id);
    for task in tasks {
        let task_id = task
            .get("task_id")
            .and_then(Value::as_str)
            .with_context(|| format!("{artifact} prompt task is missing task_id"))?;
        let passed = task
            .get("passed")
            .and_then(Value::as_bool)
            .with_context(|| format!("{artifact} prompt task {task_id:?} is missing passed"))?;
        let quality_eligible = value
            .get("quality_eligible")
            .and_then(Value::as_bool)
            .unwrap_or(true)
            && task
                .get("quality_eligible")
                .and_then(Value::as_bool)
                .unwrap_or(true)
            && !(config_prefix == "judge"
                && task.get("verdict").and_then(Value::as_str) == Some("unknown"));
        let tracked_results_json = match task.get("tracked_results") {
            None => "[]".to_string(),
            Some(value) if value.is_array() => {
                serde_json::to_string(value).context("serializing prompt tracked results")?
            }
            Some(_) => {
                anyhow::bail!("{artifact} prompt task {task_id:?} tracked_results is not an array")
            }
        };
        metadata.prompt_tasks.push(PromptTaskInsert {
            task_id: task_id.to_string(),
            class: opt_string(task.get("class")),
            pass_metric: None,
            pass_k: None,
            passed,
            quality_eligible,
            latency_ms: opt_u64(task.get("latency_ms")),
            response_id: opt_string(task.get("response_id")),
            requested_model: opt_string(task.get("requested_model")),
            response_model: opt_string(task.get("response_model")),
            prompt_hash: opt_string(task.get("prompt_hash")),
            rubric_hash: opt_string(task.get("rubric_hash")),
            tracked_results_json,
            input_units: opt_u64(task.get("prompt_tokens")),
            output_units: opt_u64(task.get("completion_tokens")),
            total_units: opt_u64(task.get("total_tokens")),
            cost_usd: task.get("cost_usd").and_then(Value::as_f64),
            output_text: opt_string(task.get("output")),
            evidence_json: serde_json::to_string(task).context("serializing prompt task row")?,
        });
    }
    Ok(())
}

/// Extract a [`JudgeLicenceInsert`] from an agentic-judge evidence JSON's
/// `calibration` object, when present and non-null. Reads the fields
/// verbatim from the evidence's already-computed `CalibrationRecord` — this
/// does not recompute agreement, κ, or the licence key, it only shapes them
/// for the `judge_licences` upsert.
fn judge_licence_from_evidence(value: &Value) -> Option<JudgeLicenceInsert> {
    let calibration = value.get("calibration")?;
    if calibration.is_null() {
        return None;
    }
    let licence_key = calibration.get("licence_key")?.as_str()?.to_string();
    if licence_key.is_empty() {
        // A calibration record predating the licence_key field (or one built
        // outside this run's licence-key computation) has nothing stable to
        // key a standing licence on — skip rather than collide every
        // key-less record onto one empty-string row.
        return None;
    }
    Some(JudgeLicenceInsert {
        licence_key,
        judge_model: calibration
            .get("judge_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        unlocked: calibration
            .get("unlocked")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        n: calibration.get("n").and_then(Value::as_u64).unwrap_or(0),
        agreement: calibration
            .get("agreement")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        cohen_kappa: calibration
            .get("cohen_kappa")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        false_positive_rate: calibration
            .get("false_positive_rate")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        false_negative_rate: calibration
            .get("false_negative_rate")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        unlock_threshold: calibration
            .get("unlock_threshold")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        self_evaluation_bias_risk: calibration
            .get("self_evaluation_bias_risk")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        generator_id: opt_string(calibration.get("generator_id")),
        calibration_json: calibration.to_string(),
    })
}

pub(super) fn merge_spec_metadata(
    metadata: &mut EvidenceMetadata,
    artifact: &str,
    value: &Value,
) -> Result<()> {
    metadata.runner_kind = value
        .get("runner")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.runner_kind.take());
    metadata.spec_path = value
        .get("spec")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.spec_path.take());
    metadata.evidence_path = Some(artifact.to_string());
    if let Some(signal) = value.get("reliability_failure") {
        metadata.reliability_failure = if signal.is_null() {
            None
        } else {
            Some(
                serde_json::from_value(signal.clone())
                    .with_context(|| format!("{artifact} reliability_failure is malformed"))?,
            )
        };
    }

    let is_key_recall = metadata.runner_kind.as_deref() == Some("key_recall");
    let has_pass_k = value.get("pass_k").is_some_and(|pass_k| !pass_k.is_null());
    if has_pass_k {
        let prior_task_count = metadata.prompt_tasks.len();
        metadata.config_id = Some(merge_pass_k_task_rows(metadata, artifact, value)?);
        if is_key_recall {
            metadata.prompt_tasks.truncate(prior_task_count);
        }
    } else if metadata.config_id.is_none() {
        metadata.config_id = value
            .get("corpus")
            .and_then(|corpus| corpus.get("candidate_id"))
            .and_then(Value::as_str)
            .map(str::to_string);
    }
    Ok(())
}

fn required_nonempty_str<'a>(value: Option<&'a Value>, field: &str) -> Result<&'a str> {
    let value = value
        .and_then(Value::as_str)
        .with_context(|| format!("missing required {field}"))?;
    if value.trim().is_empty() {
        anyhow::bail!("required {field} is empty");
    }
    Ok(value)
}

pub(super) fn pass_k_config_id(
    arena_id: &str,
    arena_version: &str,
    composition_hash: &str,
    candidate_id: &str,
) -> Result<String> {
    let identity_json =
        serde_json::to_vec(&(arena_id, arena_version, composition_hash, candidate_id))
            .context("serializing pass^k execution identity")?;
    Ok(format!(
        "{candidate_id}:execution={}",
        stable_hash_bytes([identity_json.as_slice()])
    ))
}

/// Reduce validated per-trial pass^k evidence to one comparable row per task.
fn merge_pass_k_task_rows(
    metadata: &mut EvidenceMetadata,
    artifact: &str,
    value: &Value,
) -> Result<String> {
    let pass_k = value
        .get("pass_k")
        .and_then(Value::as_object)
        .with_context(|| format!("{artifact} pass_k is not an object"))?;
    let metric = required_nonempty_str(
        pass_k.get("score").and_then(|score| score.get("metric")),
        "pass_k.score.metric",
    )?;
    let k = pass_k
        .get("k")
        .and_then(Value::as_u64)
        .with_context(|| format!("{artifact} is missing numeric pass_k.k"))?;
    if k < 2 {
        anyhow::bail!("{artifact} has invalid pass_k.k={k}; k must be at least 2");
    }
    let tasks = value
        .get("tasks")
        .and_then(Value::as_array)
        .with_context(|| format!("{artifact} pass^k evidence is missing tasks"))?;
    if tasks.is_empty() {
        anyhow::bail!("{artifact} pass^k evidence has no tasks");
    }

    let mut by_task: BTreeMap<&str, (BTreeSet<u64>, bool)> = BTreeMap::new();
    let mut execution_identity: Option<(&str, &str, &str, &str)> = None;
    for task in tasks {
        let task_id = required_nonempty_str(task.get("task_id"), "tasks[].task_id")?;
        let trial = task
            .get("trial")
            .and_then(Value::as_u64)
            .with_context(|| format!("{artifact} task {task_id:?} is missing numeric trial"))?;
        let missed = task
            .get("missed")
            .and_then(Value::as_u64)
            .with_context(|| format!("{artifact} task {task_id:?} is missing numeric missed"))?;
        let false_positives = task
            .get("false_positives")
            .and_then(Value::as_u64)
            .with_context(|| {
                format!("{artifact} task {task_id:?} is missing numeric false_positives")
            })?;
        let identity = (
            required_nonempty_str(task.get("arena_id"), "tasks[].arena_id")?,
            required_nonempty_str(task.get("arena_version"), "tasks[].arena_version")?,
            required_nonempty_str(task.get("composition_hash"), "tasks[].composition_hash")?,
            required_nonempty_str(task.get("candidate_id"), "tasks[].candidate_id")?,
        );
        match execution_identity {
            None => execution_identity = Some(identity),
            Some(expected) if expected != identity => {
                anyhow::bail!(
                    "{artifact} pass^k tasks contain mixed arena/candidate execution identities"
                );
            }
            _ => {}
        }
        let dropped = task
            .get("dropped_invalid")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let trial_passed = task.get("error").is_none_or(Value::is_null)
            && task.get("scorer_error").is_none_or(Value::is_null)
            && dropped == 0
            && missed == 0
            && false_positives == 0;
        let entry = by_task
            .entry(task_id)
            .or_insert_with(|| (BTreeSet::new(), true));
        if !entry.0.insert(trial) {
            anyhow::bail!("{artifact} task {task_id:?} has duplicate trial id {trial}");
        }
        entry.1 &= trial_passed;
    }

    let mut expected_trials: Option<&BTreeSet<u64>> = None;
    for (task_id, (trials, _)) in &by_task {
        if trials.len() as u64 != k {
            anyhow::bail!(
                "{artifact} task {task_id:?} has {} distinct trials but pass_k.k is {k}",
                trials.len()
            );
        }
        match expected_trials {
            None => expected_trials = Some(trials),
            Some(expected) if expected != trials => {
                anyhow::bail!("{artifact} pass^k tasks have mismatched trial id sets");
            }
            _ => {}
        }
    }

    let (arena_id, arena_version, composition_hash, candidate_id) =
        execution_identity.context("pass^k evidence has no execution identity")?;
    let corpus = value.get("corpus");
    for (field, expected) in [
        ("arena_id", arena_id),
        ("arena_version", arena_version),
        ("composition_hash", composition_hash),
        ("candidate_id", candidate_id),
    ] {
        if let Some(actual) = corpus
            .and_then(|corpus| corpus.get(field))
            .and_then(Value::as_str)
        {
            if actual != expected {
                anyhow::bail!(
                    "{artifact} corpus.{field} does not match the scored task execution identity"
                );
            }
        }
    }

    for (task_id, (_, passed)) in by_task {
        metadata.prompt_tasks.push(PromptTaskInsert {
            task_id: task_id.to_string(),
            class: None,
            pass_metric: Some(metric.to_string()),
            pass_k: Some(k),
            passed,
            quality_eligible: true,
            latency_ms: None,
            response_id: None,
            requested_model: None,
            response_model: None,
            prompt_hash: None,
            rubric_hash: None,
            tracked_results_json: "[]".to_string(),
            input_units: None,
            output_units: None,
            total_units: None,
            cost_usd: None,
            output_text: None,
            evidence_json: serde_json::json!({
                "task_id": task_id,
                "metric": metric,
                "k": k,
                "pass_k_all_trials_matched": passed,
            })
            .to_string(),
        });
    }
    pass_k_config_id(arena_id, arena_version, composition_hash, candidate_id)
}

/// Extract config/harness/task-row metadata from a `harbor_task` runner's
/// `crucible.harbor_run_evidence.v1` artifact (backlog/Powder crucible-034).
/// Harbor's `--agent` selection *is* the harness identity concept
/// [`EvidenceMetadata::harness`] already tracks for prompt/judge runs (a real
/// coding agent executing inside the container, not just a model call), so it
/// is recorded there rather than left unset. Best-effort like
/// [`merge_spec_metadata`]: a task row missing an expected field is skipped
/// rather than failing the whole run's persistence.
fn merge_harbor_metadata(metadata: &mut EvidenceMetadata, artifact: &str, value: &Value) {
    metadata.runner_kind = value
        .get("runner")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.runner_kind.take());
    metadata.model = value
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.model.take());
    metadata.spec_path = value
        .get("spec")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.spec_path.take());
    metadata.evidence_path = Some(artifact.to_string());

    let agent = value
        .get("agent")
        .and_then(Value::as_str)
        .unwrap_or("agent")
        .to_string();
    metadata.harness = Some(agent.clone());
    let model = metadata.model.as_deref().unwrap_or("default");
    let agent_kwargs = value.get("agent_kwargs");
    metadata.harbor_version = value
        .get("harbor_version")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string);
    metadata.harbor_composition = value
        .get("composition")
        .and_then(Value::as_str)
        .or_else(|| {
            agent_kwargs
                .and_then(|value| value.get("composition"))
                .and_then(Value::as_str)
        })
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string);
    metadata.harbor_reasoning_effort = value
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .or_else(|| {
            agent_kwargs
                .and_then(|value| value.get("reasoning_effort"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            agent_kwargs
                .and_then(|value| value.get("thinking"))
                .and_then(Value::as_str)
        })
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string);
    metadata.harbor_network_authority = value
        .get("network_authority")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string);
    metadata.harbor_agent_kwargs_digest = value
        .get("agent_kwargs_digest")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .or_else(|| canonical_agent_kwargs_digest(agent_kwargs).ok());
    metadata.harbor_agent_allowed_hosts_digest = value
        .get("agent_allowed_hosts_digest")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .or_else(|| canonical_agent_allowed_hosts_digest(value.get("agent_allowed_hosts")).ok());
    let mut identity = BTreeMap::new();
    for (key, value) in [
        ("harbor_version", metadata.harbor_version.as_deref()),
        ("composition", metadata.harbor_composition.as_deref()),
        (
            "reasoning_effort",
            metadata.harbor_reasoning_effort.as_deref(),
        ),
        (
            "network_authority",
            metadata.harbor_network_authority.as_deref(),
        ),
        (
            "agent_kwargs_digest",
            metadata.harbor_agent_kwargs_digest.as_deref(),
        ),
        (
            "agent_allowed_hosts_digest",
            metadata.harbor_agent_allowed_hosts_digest.as_deref(),
        ),
    ] {
        if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
            identity.insert(key, value.to_string());
        }
    }
    let config_id = format!(
        "harbor:{agent}:{model}:json={}",
        serde_json::to_string(&identity).expect("Harbor metadata identity is serializable")
    );
    metadata.config_id = Some(config_id);
    // Backlog 974: this env-backed run's declared resource envelope, when
    // its corpus author configured one — persisted verbatim so
    // `compare_configs` can flag a mismatch, or an uncontrolled comparison.
    metadata.resource_envelope = value
        .get("resource_envelope")
        .filter(|envelope| !envelope.is_null())
        .map(Value::to_string);

    let Some(tasks) = value.get("tasks").and_then(Value::as_array) else {
        return;
    };
    for task in tasks {
        let Some(task_id) = task.get("task_id").and_then(Value::as_str) else {
            continue;
        };
        let passed = task.get("passed").and_then(Value::as_bool);
        let reward = task.get("reward").and_then(Value::as_f64);
        let declared_quality_eligible = task
            .get("quality_eligible")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let reliability_failure = task
            .get("reliability_failure")
            .filter(|value| !value.is_null())
            .cloned();
        let quality_eligible = declared_quality_eligible
            && passed.is_some()
            && reward.is_some()
            && reliability_failure.is_none();
        let reliability_failure_json = reliability_failure
            .or_else(|| {
                (!quality_eligible).then(|| {
                    serde_json::json!({
                        "code": "harbor_outcome_missing",
                        "retryable": false
                    })
                })
            })
            .map(|value| value.to_string());
        let reward_breakdown_json = task
            .get("reward_breakdown")
            .cloned()
            .unwrap_or(Value::Null)
            .to_string();
        let agent_name = task
            .get("agent")
            .and_then(Value::as_str)
            .unwrap_or(&agent)
            .to_string();
        let harbor_task_ref = task
            .get("harbor_task_ref")
            .and_then(Value::as_str)
            .unwrap_or(task_id)
            .to_string();
        let latency_ms = task.get("latency_ms").and_then(Value::as_u64);
        let verifier_summary = task
            .get("verifier_summary")
            .and_then(Value::as_str)
            .map(str::to_string);
        let artifacts_json = task
            .get("artifacts")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()))
            .to_string();
        metadata.harbor_tasks.push(HarborTaskInsert {
            task_id: task_id.to_string(),
            comparison_task_digest: task
                .get("comparison_task_digest")
                .and_then(Value::as_str)
                .map(str::to_string),
            quality_eligible,
            passed: passed.unwrap_or(false),
            reward: reward.unwrap_or(0.0),
            reward_breakdown_json,
            reliability_failure_json,
            agent_name,
            harbor_task_ref,
            latency_ms,
            verifier_summary,
            artifacts_json,
            evidence_json: task.to_string(),
        });
    }
}

fn read_json_artifact(path: &Path) -> Result<Value> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading run evidence artifact {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {} as JSON", path.display()))
}

fn artifact_kind(path: &str) -> &'static str {
    if path.ends_with("prompt-run.json") {
        "prompt_run_evidence"
    } else if path.ends_with("task-results.json") {
        "task_results"
    } else if path.ends_with("run-report.json") {
        "run_report"
    } else if path.ends_with("-trace.json") {
        "trace"
    } else if path.ends_with(".json") {
        "json"
    } else if path.ends_with(".html") {
        "html"
    } else if path.ends_with(".md") {
        "markdown"
    } else {
        "artifact"
    }
}

fn opt_string(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_string)
}

fn opt_u64(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64)
}

fn provenance_model(metadata: &EvidenceMetadata) -> String {
    metadata
        .model
        .clone()
        .or_else(|| {
            metadata
                .prompt_tasks
                .first()
                .and_then(|task| task.requested_model.clone())
        })
        .unwrap_or_else(|| "deterministic".to_string())
}

fn provenance_model_version(metadata: &EvidenceMetadata) -> Option<String> {
    let mut versions = metadata
        .prompt_tasks
        .iter()
        .filter_map(|task| task.response_model.as_deref())
        .filter(|version| !version.is_empty());
    let first = versions.next()?;
    versions
        .all(|version| version == first)
        .then(|| first.to_string())
}

fn provenance_temperature(metadata: &EvidenceMetadata) -> Option<f64> {
    if metadata.temperature.is_some() {
        return metadata.temperature;
    }
    if metadata.model.is_none() && metadata.prompt_tasks.is_empty() {
        return Some(0.0);
    }
    None
}

fn combined_hash(values: Vec<&str>) -> String {
    match values.as_slice() {
        [] => String::new(),
        [single] => (*single).to_string(),
        many => stable_hash_bytes(many.iter().map(|value| value.as_bytes())),
    }
}

fn declared_fixture_refs(spec_path: Option<&str>) -> Result<Vec<FixtureRef>> {
    let Some(spec_path) = spec_path else {
        return Ok(Vec::new());
    };
    let Ok(text) = std::fs::read_to_string(spec_path) else {
        eprintln!("warning: could not read eval spec for fixture refs {spec_path}; omitting");
        return Ok(Vec::new());
    };
    let Ok(spec) = serde_json::from_str::<EvalSpec>(&text) else {
        eprintln!("warning: could not parse {spec_path} as EvalSpec for fixture refs; omitting");
        return Ok(Vec::new());
    };
    Ok(spec.fixtures)
}

fn format_rfc3339_ms(unix_ms: i64) -> Result<String> {
    let nanos = i128::from(unix_ms) * 1_000_000;
    let timestamp =
        OffsetDateTime::from_unix_timestamp_nanos(nanos).context("building run timestamp")?;
    Ok(rfc3339_millis(timestamp))
}
