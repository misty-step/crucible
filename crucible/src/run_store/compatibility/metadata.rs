use super::*;

#[derive(Debug)]
pub(in crate::run_store) struct EvidenceMetadata {
    pub(super) runner_kind: Option<String>,
    pub(super) config_id: Option<String>,
    pub(super) provider: Option<String>,
    pub(super) model: Option<String>,
    pub(super) evidence_path: Option<String>,
    pub(super) spec_path: Option<String>,
    /// Pointer to a `crucible.trace.v1` artifact recognized among this run's
    /// artifacts (backlog 030). `None` when no artifact carries that schema.
    pub(super) trace_path: Option<String>,
    pub(super) temperature: Option<f64>,
    pub(super) max_output_units: Option<u64>,
    /// Agent harness identity, e.g. `claude-code` (backlog 027).
    pub(super) harness: Option<String>,
    /// Tool ids available to the harness, stored as a JSON array string —
    /// the same shape [`StoredRun::tool_allowlist`] parses back out of.
    pub(super) tool_allowlist: Option<String>,
    /// One structured Daedalus execution or scorer failure. Individual trial
    /// rows retain every detail; legacy report import also normalizes this field.
    pub(in crate::run_store) reliability_failure: Option<ReliabilityFailure>,
    pub(super) prompt_tasks: Vec<PromptTaskInsert>,
    /// Per-task Harbor outcomes, present when the evidence is
    /// `crucible.harbor_run_evidence.v1` (backlog/Powder crucible-034).
    pub(super) harbor_tasks: Vec<HarborTaskInsert>,
    /// A judge's calibration measurement from this run, when the evidence is
    /// `crucible.agentic_judge_evidence.v1` and carries a non-null
    /// `calibration` (backlog 029). Upserted into `judge_licences` so a
    /// judge's unlock state is queryable across runs by
    /// [`crucible_core::judge_licence_key`], not recomputed from scratch and
    /// discarded each run.
    pub(super) judge_licence: Option<JudgeLicenceInsert>,
    /// [`StoredRun::trusted`] (backlog 971): `true` unless this evidence is an
    /// `agentic_judge` run whose `calibration` was missing or
    /// `unlocked: false`. Set in [`EvidenceMetadata::default`] and only ever
    /// overridden downward by `merge_prompt_metadata` for a judge run — a run
    /// with no judge evidence at all never has a reason to distrust itself.
    pub(super) trusted: bool,
    /// [`StoredRun::scoring_id`] (backlog 974): the grader/scoring-method
    /// identity already folded into `config_id` — carried as its own field
    /// too so `compare_configs` can test "did only the scoring axis differ"
    /// without parsing the `config_id` string. Empty for runner kinds this
    /// does not apply to (`harbor_task`).
    pub(super) scoring_id: String,
    /// [`StoredRun::resource_envelope`] (backlog 974): the raw
    /// [`crucible_core::ResourceEnvelope`] JSON declared by an env-backed
    /// (`harbor_task`) run's sandbox config, when one was declared. `None`
    /// for every other runner kind, and for a `harbor_task` run whose corpus
    /// author never configured one.
    pub(super) resource_envelope: Option<String>,
    pub(super) harbor_version: Option<String>,
    pub(super) harbor_composition: Option<String>,
    pub(super) harbor_reasoning_effort: Option<String>,
    pub(super) harbor_network_authority: Option<String>,
    pub(super) harbor_agent_kwargs_digest: Option<String>,
    pub(super) harbor_agent_allowed_hosts_digest: Option<String>,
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
pub(super) struct JudgeLicenceInsert {
    pub(super) licence_key: String,
    pub(super) judge_model: String,
    pub(super) unlocked: bool,
    pub(super) n: u64,
    pub(super) agreement: f64,
    pub(super) cohen_kappa: f64,
    pub(super) false_positive_rate: f64,
    pub(super) false_negative_rate: f64,
    pub(super) unlock_threshold: f64,
    pub(super) self_evaluation_bias_risk: bool,
    pub(super) generator_id: Option<String>,
    pub(super) calibration_json: String,
}

#[derive(Debug, Clone)]
pub(super) struct PromptTaskInsert {
    pub(super) task_id: String,
    pub(super) class: Option<String>,
    pub(super) pass_metric: Option<String>,
    pub(super) pass_k: Option<u64>,
    pub(super) passed: bool,
    pub(super) quality_eligible: bool,
    pub(super) latency_ms: Option<u64>,
    pub(super) response_id: Option<String>,
    pub(super) requested_model: Option<String>,
    pub(super) response_model: Option<String>,
    pub(super) prompt_hash: Option<String>,
    pub(super) rubric_hash: Option<String>,
    pub(super) tracked_results_json: String,
    pub(super) input_units: Option<u64>,
    pub(super) output_units: Option<u64>,
    pub(super) total_units: Option<u64>,
    pub(super) cost_usd: Option<f64>,
    pub(super) output_text: Option<String>,
    pub(super) evidence_json: String,
}

#[derive(Debug, Clone)]
pub(super) struct HarborTaskInsert {
    pub(super) task_id: String,
    pub(super) comparison_task_digest: Option<String>,
    pub(super) quality_eligible: bool,
    pub(super) passed: bool,
    pub(super) reward: f64,
    pub(super) reward_breakdown_json: String,
    pub(super) reliability_failure_json: Option<String>,
    pub(super) agent_name: String,
    pub(super) harbor_task_ref: String,
    pub(super) latency_ms: Option<u64>,
    pub(super) verifier_summary: Option<String>,
    pub(super) artifacts_json: String,
    pub(super) evidence_json: String,
}
pub(super) fn extract_metadata(eval: &EvalReport) -> Result<EvidenceMetadata> {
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

pub(in crate::run_store) fn merge_spec_metadata(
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

pub(in crate::run_store) fn pass_k_config_id(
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

pub(super) fn read_json_artifact(path: &Path) -> Result<Value> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading run evidence artifact {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {} as JSON", path.display()))
}

pub(super) fn artifact_kind(path: &str) -> &'static str {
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
