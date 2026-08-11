use super::*;

mod identity;
use super::runner_exchange::{canonical_redacted_json, insert_runner_exchange_record};
pub(in crate::run_store) use identity::harbor_receipt_config_id;
use identity::{
    normalize_receipt_identity, projected_harbor_refs, same_ref_identity, PreparedHarborTrial,
    ProjectedHarborRefs,
};
pub(crate) use identity::{prevalidate_harbor_trial, HarborTrialProjection};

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
