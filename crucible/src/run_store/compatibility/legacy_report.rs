use super::metadata::{
    artifact_kind, extract_metadata, read_json_artifact, EvidenceMetadata, JudgeLicenceInsert,
};
use super::*;

static INVOCATION_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Import a legacy run report and normalize its terminal fields from report
/// evidence. Registered native execution must use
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
    let registered_report = registration.is_some();
    let mut conn = open_initialized(db_path)?;
    let report_json = serde_json::to_string(report).context("serializing run report")?;
    let invocation_id = match registration {
        Some(registration) => format!(
            "ordinary:{}",
            stable_hash_bytes([
                &b"crucible.ordinary.invocation.v1"[..],
                registration.identity.attempt_id.as_bytes(),
            ])
        ),
        None => {
            let now_ms = now_unix_ms()?;
            let counter = INVOCATION_COUNTER.fetch_add(1, Ordering::Relaxed);
            format!("run-{now_ms}-{}-{counter}", std::process::id())
        }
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
                if metadata.runner_kind.as_deref() == Some("harbor_task") && !registered_report {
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
            if runner_kind != "harbor_task" || registered_report {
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
