use super::*;
#[derive(Debug, Clone, Default)]
pub(crate) struct HarborIngestOptions {
    pub root: PathBuf,
    pub cell_id: Option<String>,
    pub cell_run_id: Option<String>,
    pub task_set_digest: Option<String>,
    pub task_set_size: Option<u64>,
    pub retry_policy_digest: Option<String>,
    pub agent_kwargs_base_digest: Option<String>,
    pub campaign_id: Option<String>,
    pub stage_manifest_digest: Option<String>,
    pub trial_id: Option<String>,
    pub crucible_run_id: Option<String>,
    pub source_cluster: Option<String>,
    pub task_digest: Option<String>,
    pub comparison_task_digest: Option<String>,
    pub row_id: Option<String>,
    pub cohort_id: Option<String>,
    pub baseline_id: Option<String>,
    pub cell_kind: Option<String>,
    pub profile_digest: Option<String>,
    pub composition: Option<String>,
    pub composition_digest: Option<String>,
    pub context_digest: Option<String>,
    pub skill_digest: Option<String>,
    pub mcp_digest: Option<String>,
    pub tool_manifest_digest: Option<String>,
    pub default_resolution_source: Option<String>,
    pub grader_receipt_ref: Option<String>,
    pub transcript_ref: Option<String>,
}
#[derive(Debug, Clone, Default, Deserialize)]
struct HarborTrialFields {
    #[serde(default)]
    fallback_used: Option<bool>,
    #[serde(default)]
    assistant_turns: Option<u64>,
    #[serde(default)]
    turn_count: Option<u64>,
    #[serde(default)]
    path_escape: Option<bool>,
    #[serde(default)]
    network_attempt: Option<bool>,
    #[serde(default)]
    trial_status: Option<String>,
    #[serde(default)]
    exception_info: Option<Value>,
}

#[derive(Debug, Clone)]
struct HarborTrialInput {
    value: Value,
    fields: HarborTrialFields,
}
impl HarborTrialInput {
    fn parse(value: Value) -> Result<Self> {
        if !value.is_object() {
            bail!("Harbor trial input must be a JSON object");
        }
        let fields =
            serde_json::from_value(value.clone()).context("parsing typed Harbor trial fields")?;
        Ok(Self { value, fields })
    }
    fn as_value(&self) -> &Value {
        &self.value
    }
    fn into_value(self) -> Value {
        self.value
    }
    fn get(&self, key: &str) -> Option<&Value> {
        self.value.get(key)
    }
    fn as_object(&self) -> Option<&serde_json::Map<String, Value>> {
        self.value.as_object()
    }
}

fn reconcile_identity(
    field: &str,
    values: impl IntoIterator<Item = Option<String>>,
) -> Result<Option<String>> {
    reconcile(field, values, |field| {
        format!("Harbor identity field {field} is contradictory")
    })
}

fn require_identity(
    field: &str,
    option: Option<String>,
    request_payload: Option<&serde_json::Map<String, Value>>,
    payload: Option<&serde_json::Map<String, Value>>,
    trial: &HarborTrialInput,
) -> Result<String> {
    reconcile_identity(
        field,
        [
            option,
            checked_string(request_payload, field)?,
            checked_string(payload, field)?,
            checked_string(trial, field)?,
        ],
    )?
    .with_context(|| format!("Harbor ingest requires {field}"))
}
fn classify_infrastructure_error(
    status: ExchangeStatus,
    code: Option<&str>,
) -> Option<(&'static str, &'static str)> {
    let code = code.unwrap_or_default();
    if let Some(policy) = harbor_reliability_policy(code) {
        return Some((policy.class, policy.stage));
    }
    if status == ExchangeStatus::MalformedOutput
        || matches!(
            code,
            "malformed_output" | "invalid_result" | "invalid_evidence"
        )
        || code.contains("malformed")
    {
        return Some(("receipt", "collect"));
    }
    if code.contains("ambient") || code.contains("credential_authority") {
        return Some(("scope", "launch"));
    }
    if code.contains("filesystem_authority")
        || code.contains("authority_refused")
        || code == "workspace_missing"
    {
        return Some(("scope", "launch"));
    }
    if code.contains("network") || code.contains("allowlist") || code.contains("anonymous") {
        return Some(("route", "launch"));
    }
    if code.ends_with("_limit_exceeded") {
        let stage = if status == ExchangeStatus::Refused {
            "launch"
        } else {
            "run"
        };
        return Some(("harness", stage));
    }
    if code == "transcript_unavailable" {
        return Some(("receipt", "collect"));
    }
    if status == ExchangeStatus::Timeout || code == "timeout" {
        return Some(("timeout", "run"));
    }
    if matches!(code, "spawn_error" | "pipe_capture_error" | "process_exit") {
        return Some(("harness", "run"));
    }
    if code.contains("sandbox") {
        return Some(("harness", "launch"));
    }
    if status == ExchangeStatus::Refused {
        return Some(("route", "launch"));
    }
    None
}
/// Classify whether a canonical Harbor reliability policy represents runtime
/// work that failed, rather than an invalid or non-runtime receipt.
pub(crate) fn harbor_reliability_is_runtime(
    policy: crucible_core::HarborReliabilityPolicy,
    retryable: bool,
) -> bool {
    matches!(policy.class, "timeout" | "execution" | "runtime")
        || (policy.class == "provider" && retryable)
        || matches!(
            policy.code,
            "adapter_timeout"
                | "harbor_timeout"
                | "harbor_execution_failed"
                | "harbor_job_setup_failed"
                | "harbor_spawn_failed"
                | "harbor_status_failed"
                | "harbor_output_failed"
                | "harbor_process_failed"
                | "harbor_trial_missing"
                | "harbor_trial_evidence_unreadable"
                | "provider_request_failed"
                | "provider_rate_limited"
                | "max_turns_exceeded"
        )
}

pub(crate) struct PreparedHarborIngest {
    pub receipt: CanonicalTaskReceipt,
    pub trial: Value,
}

pub(crate) fn prepare_harbor_ingest(
    request_path: &Path,
    result_path: &Path,
    trial_path: &Path,
    grader_path: Option<&Path>,
    options: &HarborIngestOptions,
    db_path: &Path,
) -> Result<(
    RunnerExchangeRequest,
    RunnerExchangeResult,
    PreparedHarborIngest,
)> {
    let request: RunnerExchangeRequest = read_json(request_path)?;
    let result: RunnerExchangeResult = read_json(result_path)?;
    request
        .validate()
        .map_err(|errors| anyhow::anyhow!("runner exchange request rejected: {errors:?}"))?;
    result
        .validate_against(&request)
        .map_err(|errors| anyhow::anyhow!("runner exchange result rejected: {errors:?}"))?;
    let trial_value: Value = read_json(trial_path)?;
    let trial = HarborTrialInput::parse(trial_value)?;
    let grader: Option<GraderReceipt> = grader_path.map(read_json).transpose()?;
    if let Some(grader) = grader.as_ref() {
        grader.validate()?;
    }
    validate_harbor_trial_identity(&request, trial.as_value())
        .map_err(|errors| anyhow::anyhow!("Harbor trial identity rejected: {errors:?}"))?;
    let task_id = request.task_id.clone();
    let trial_task_id =
        checked_string(&trial, "task_id")?.context("Harbor ingest requires trial task_id")?;
    if trial_task_id != task_id {
        bail!("Harbor trial task_id does not match exchange task identity");
    }
    let payload = result.adapter_payload.as_object();
    let request_payload = request.adapter_payload.as_object();
    let normalized_request_failure = normalized_failure_fields(request_payload)?;
    let normalized_result_failure = normalized_failure_fields(payload)?;
    let failure_detail_ref = reconcile(
        "failure_detail_ref",
        [
            checked_string(request_payload, "failure_detail_ref")?,
            checked_string(payload, "failure_detail_ref")?,
        ],
        |field| format!("Harbor identity field {field} is contradictory"),
    )?
    .map(|value| verified_content_ref(&options.root, db_path, "failure_detail_ref", value))
    .transpose()?;
    let trial_id = require_identity(
        "trial_id",
        options.trial_id.clone(),
        request_payload,
        payload,
        &trial,
    )?;
    let campaign_id = require_identity(
        "campaign_id",
        options.campaign_id.clone(),
        request_payload,
        payload,
        &trial,
    )?;
    let stage_manifest_digest = require_identity(
        "stage_manifest_digest",
        options.stage_manifest_digest.clone(),
        request_payload,
        payload,
        &trial,
    )?;
    let crucible_run_id = require_identity(
        "crucible_run_id",
        options.crucible_run_id.clone(),
        request_payload,
        payload,
        &trial,
    )?;
    let source_cluster = require_identity(
        "source_cluster",
        options.source_cluster.clone(),
        request_payload,
        payload,
        &trial,
    )?;
    if let Some(grader) = grader.as_ref() {
        for (field, expected, actual) in [
            ("campaign_id", &campaign_id, &grader.campaign_id),
            ("trial_id", &trial_id, &grader.trial_id),
            ("task_id", &task_id, &grader.task_id),
        ] {
            if actual != expected {
                bail!("grader receipt {field} does not match Harbor trial identity");
            }
        }
    }
    let cell_kind = require_identity(
        "cell_kind",
        options.cell_kind.clone(),
        request_payload,
        payload,
        &trial,
    )?;
    let profile_digest = require_identity(
        "profile_digest",
        options.profile_digest.clone(),
        request_payload,
        payload,
        &trial,
    )?;
    let task_digest = require_identity(
        "task_digest",
        options.task_digest.clone(),
        request_payload,
        payload,
        &trial,
    )?;
    let comparison_task_digest = require_identity(
        "comparison_task_digest",
        options.comparison_task_digest.clone(),
        request_payload,
        payload,
        &trial,
    )?;
    let dockerfile_digest =
        require_identity("dockerfile_digest", None, request_payload, payload, &trial)?;
    let gateway_digest =
        require_identity("gateway_digest", None, request_payload, payload, &trial)?;
    let gateway_dockerfile_digest = require_identity(
        "gateway_dockerfile_digest",
        None,
        request_payload,
        payload,
        &trial,
    )?;
    let compose_digest =
        require_identity("compose_digest", None, request_payload, payload, &trial)?;
    let cell_id = require_identity(
        "cell_id",
        options.cell_id.clone(),
        request_payload,
        payload,
        &trial,
    )?;
    let cell_run_id = require_identity(
        "cell_run_id",
        options.cell_run_id.clone(),
        request_payload,
        payload,
        &trial,
    )?;
    let task_set_digest = require_identity(
        "task_set_digest",
        options.task_set_digest.clone(),
        request_payload,
        payload,
        &trial,
    )?;
    let task_set_size = reconcile(
        "task_set_size",
        [
            options.task_set_size,
            checked_u64(request_payload, "task_set_size")?,
            checked_u64(payload, "task_set_size")?,
            checked_u64(&trial, "task_set_size")?,
        ],
        |field| format!("Harbor identity field {field} is contradictory"),
    )?
    .context("Harbor ingest requires task_set_size")?;
    let retry_policy_digest = require_identity(
        "retry_policy_digest",
        options.retry_policy_digest.clone(),
        request_payload,
        payload,
        &trial,
    )?;
    let candidate = &request.candidate;
    let model_requested = candidate
        .model
        .as_ref()
        .map(|m| format!("{}/{}", m.provider, m.name));
    let effort_requested = candidate.reasoning_effort.clone();
    let composition_requested = reconcile_identity(
        "composition",
        [
            options.composition.clone(),
            checked_string(request_payload, "composition")?,
            checked_string(payload, "composition")?,
            checked_string(&trial, "composition")?,
        ],
    )?;
    let agent_kwargs_value = reconcile(
        "agent_kwargs",
        [
            request_payload
                .and_then(|map| map.get("agent_kwargs"))
                .cloned(),
            payload.and_then(|map| map.get("agent_kwargs")).cloned(),
        ],
        |field| format!("Harbor payload field {field} is contradictory"),
    )?;
    let agent_allowed_hosts_value = reconcile(
        "agent_allowed_hosts",
        [
            request_payload
                .and_then(|map| map.get("agent_allowed_hosts"))
                .cloned(),
            payload
                .and_then(|map| map.get("agent_allowed_hosts"))
                .cloned(),
        ],
        |field| format!("Harbor payload field {field} is contradictory"),
    )?;
    let declared_agent_kwargs_digest = reconcile_identity(
        "agent_kwargs_digest",
        [
            checked_string(request_payload, "agent_kwargs_digest")?,
            checked_string(payload, "agent_kwargs_digest")?,
        ],
    )?;
    let computed_agent_kwargs_digest = canonical_agent_kwargs_digest(agent_kwargs_value.as_ref())?;
    if agent_kwargs_value.is_some()
        && declared_agent_kwargs_digest
            .as_deref()
            .is_some_and(|digest| digest != computed_agent_kwargs_digest)
    {
        bail!("Harbor agent_kwargs digest does not match canonical request identity");
    }
    let agent_kwargs_digest = declared_agent_kwargs_digest.unwrap_or(computed_agent_kwargs_digest);
    let declared_agent_allowed_hosts_digest = reconcile_identity(
        "agent_allowed_hosts_digest",
        [
            checked_string(request_payload, "agent_allowed_hosts_digest")?,
            checked_string(payload, "agent_allowed_hosts_digest")?,
        ],
    )?;
    let computed_agent_allowed_hosts_digest =
        canonical_agent_allowed_hosts_digest(agent_allowed_hosts_value.as_ref())?;
    if agent_allowed_hosts_value.is_some()
        && declared_agent_allowed_hosts_digest
            .as_deref()
            .is_some_and(|digest| digest != computed_agent_allowed_hosts_digest)
    {
        bail!("Harbor agent_allowed_hosts digest does not match canonical request identity");
    }
    let agent_allowed_hosts_digest =
        declared_agent_allowed_hosts_digest.unwrap_or(computed_agent_allowed_hosts_digest);
    let declared_agent_kwargs_base_digest = reconcile_identity(
        "agent_kwargs_base_digest",
        [
            options.agent_kwargs_base_digest.clone(),
            checked_string(request_payload, "agent_kwargs_base_digest")?,
            checked_string(payload, "agent_kwargs_base_digest")?,
            checked_string(&trial, "agent_kwargs_base_digest")?,
        ],
    )?;
    let computed_agent_kwargs_base_digest =
        canonical_agent_kwargs_base_digest(agent_kwargs_value.as_ref())?;
    if declared_agent_kwargs_base_digest
        .as_deref()
        .is_some_and(|digest| digest != computed_agent_kwargs_base_digest)
    {
        bail!("Harbor agent_kwargs_base_digest does not match canonical request identity");
    }
    let agent_kwargs_base_digest =
        declared_agent_kwargs_base_digest.unwrap_or(computed_agent_kwargs_base_digest);
    let provider_route_resolved = reconcile_identity(
        "provider_route_resolved",
        [
            checked_string(request_payload, "provider_route_resolved")?,
            checked_string(payload, "provider_route_resolved")?,
        ],
    )?;
    let provider_effort_resolved = reconcile_identity(
        "provider_effort_resolved",
        [
            checked_string(request_payload, "provider_effort_resolved")?,
            checked_string(payload, "provider_effort_resolved")?,
        ],
    )?;
    let response_model_attestation = result.provenance.response_model.clone();
    let response_effort_attestation = checked_string(payload, "response_effort_attestation")?;
    let effort_source = checked_string(payload, "effort_source")?;
    let response_identity_verified = if cell_kind == "controlled" {
        response_model_attestation
            .as_deref()
            .zip(provider_route_resolved.as_deref())
            .zip(
                response_effort_attestation
                    .as_deref()
                    .zip(provider_effort_resolved.as_deref()),
            )
            .map(
                |((observed_model, resolved_model), (observed_effort, resolved_effort))| {
                    observed_model == resolved_model
                        && resolved_model == model_requested.as_deref().unwrap_or_default()
                        && observed_effort == resolved_effort
                        && resolved_effort == effort_requested.as_deref().unwrap_or_default()
                },
            )
    } else {
        response_model_attestation
            .as_deref()
            .zip(provider_route_resolved.as_deref())
            .map(|(observed, resolved)| observed == resolved)
    };
    let composition_digest = require_identity(
        "composition_digest",
        options.composition_digest.clone(),
        request_payload,
        payload,
        &trial,
    )?;
    let context_digest = require_identity(
        "context_digest",
        options.context_digest.clone(),
        request_payload,
        payload,
        &trial,
    )?;
    let context_manifest_digest = require_identity(
        "context_manifest_digest",
        None,
        request_payload,
        payload,
        &trial,
    )?;
    let context_pack_digest = require_identity(
        "context_pack_digest",
        None,
        request_payload,
        payload,
        &trial,
    )?;
    let skill_digest = require_identity(
        "skill_digest",
        options.skill_digest.clone(),
        request_payload,
        payload,
        &trial,
    )?;
    let mcp_digest = require_identity(
        "mcp_digest",
        options.mcp_digest.clone(),
        request_payload,
        payload,
        &trial,
    )?;
    let tool_manifest_digest = reconcile_identity(
        "tool_manifest_digest",
        [
            options.tool_manifest_digest.clone(),
            checked_string(request_payload, "tool_manifest_digest")?,
            checked_string(payload, "tool_manifest_digest")?,
            checked_string(&trial, "tool_manifest_digest")?,
        ],
    )?;
    let network_mode = require_identity("network_mode", None, request_payload, payload, &trial)?;
    let transport_network_mode = require_identity(
        "transport_network_mode",
        None,
        request_payload,
        payload,
        &trial,
    )?;
    let network_enforcement = require_identity(
        "network_enforcement",
        None,
        request_payload,
        payload,
        &trial,
    )?;
    let task_network_enforcement = require_identity(
        "task_network_enforcement",
        None,
        request_payload,
        payload,
        &trial,
    )?;
    let grader_hard_pass = grader.as_ref().map(|value| value.hard_pass);
    let grader_points = grader.as_ref().map(|value| value.task_points);
    if let Some(error) = result.error.as_ref() {
        if !is_lower_snake_token(&error.code) {
            bail!("Harbor exchange error code must be a lower_snake_case token");
        }
    }
    let exchange_infrastructure_failure = classify_infrastructure_error(
        result.status,
        result.error.as_ref().map(|error| error.code.as_str()),
    )
    .map(|(class, stage)| {
        (
            class.to_string(),
            stage.to_string(),
            result
                .error
                .as_ref()
                .map(|error| error.code.clone())
                .unwrap_or_else(|| "exchange_refused".to_string()),
        )
    });
    let fallback = trial.fields.fallback_used == Some(true)
        || payload
            .and_then(|p| p.get("fallback_used"))
            .and_then(Value::as_bool)
            == Some(true);
    let turns = trial.fields.assistant_turns.or(trial.fields.turn_count);
    let scope_violation =
        trial.fields.path_escape == Some(true) || trial.fields.network_attempt == Some(true);
    let trial_failure = normalized_failure_fields(trial.as_object())?;
    let harbor_exception = trial.fields.exception_info.is_some();
    let harbor_outcome = harbor_outcome(trial.as_value());
    let (reward, harbor_reliability) = match &harbor_outcome {
        HarborOutcome::Quality(reward) => (Some(reward.value), None),
        HarborOutcome::Reliability(failure) => (None, Some(failure)),
    };
    let derived_reliability = if fallback {
        Some("fallback_detected")
    } else if turns.is_some_and(|count| count > 12) {
        Some("max_turns_exceeded")
    } else if scope_violation {
        Some("confinement_violation")
    } else if harbor_exception {
        let failure = harbor_reliability.context("Harbor exception lacks reliability detail")?;
        Some(failure.code)
    } else if trial_failure.is_some() {
        None
    } else if result.status == ExchangeStatus::Success && harbor_reliability.is_some() {
        let failure =
            harbor_reliability.context("Harbor reward failure lacks reliability detail")?;
        Some(failure.code)
    } else if result.status == ExchangeStatus::Success && response_identity_verified != Some(true) {
        Some("response_identity_unverified")
    } else if let Some(error) = result.error.as_ref() {
        Some(error.code.as_str())
    } else if result.status != ExchangeStatus::Success {
        Some("exchange_non_success")
    } else {
        None
    };
    let explicit_failure = reconcile(
        "failure_projections",
        [
            exchange_infrastructure_failure,
            trial_failure,
            normalized_request_failure,
            normalized_result_failure,
        ],
        |_| "Harbor failure projections are contradictory".to_string(),
    )?;
    let reliability_failure = if let Some(explicit) = explicit_failure {
        Some(explicit)
    } else if let Some(code) = derived_reliability {
        let policy = harbor_reliability_policy(code)
            .context("Harbor reliability code has no canonical policy")?;
        Some((
            policy.class.to_string(),
            policy.stage.to_string(),
            policy.code.to_string(),
        ))
    } else {
        None
    };
    if let Some((class, stage, code)) = reliability_failure.as_ref() {
        if let Some(policy) = harbor_reliability_policy(code) {
            if class.as_str() != policy.class || stage.as_str() != policy.stage {
                bail!(
                    "Harbor reliability envelope contradicts canonical code {code:?}: expected {}/{}, got {class}/{stage}",
                    policy.class,
                    policy.stage
                );
            }
            if let Some(error) = result.error.as_ref() {
                if error.retryable != policy.retryable {
                    bail!(
                        "Harbor exchange error retryable contradicts canonical code {code:?}: expected {}, got {}",
                        policy.retryable,
                        error.retryable
                    );
                }
            }
        }
    }
    if trial.fields.trial_status.as_deref() == Some("reliability_failure")
        && reliability_failure.is_none()
    {
        bail!("Harbor reliability trial status lacks a matching failure signal");
    }
    let trial_status = if reliability_failure.is_some() || result.status != ExchangeStatus::Success
    {
        "reliability_failure"
    } else if grader_hard_pass == Some(true) {
        "success"
    } else {
        "quality_failure"
    };
    if trial_status != "reliability_failure" {
        let reward = reward.context("Harbor quality outcome requires a bounded numeric reward")?;
        let grader = grader
            .as_ref()
            .context("success or quality failure requires a grader receipt")?;
        if grader.hard_pass != (reward == 1.0) || grader.task_points != reward {
            bail!("grader receipt does not match Harbor reward");
        }
    }
    if trial_status != "reliability_failure" && grader.is_none() {
        bail!("success or quality failure requires a grader receipt");
    }
    let (grader_hard_pass, task_points) = if trial_status == "reliability_failure" {
        (None, None)
    } else {
        (
            Some(grader_hard_pass.context("grader receipt requires boolean hard_pass")?),
            Some(grader_points.context("grader receipt requires numeric task_points")?),
        )
    };
    let (failure_class, failure_stage, failure_code) = reliability_failure
        .map(|(class, stage, code)| (Some(class), Some(stage), Some(code)))
        .unwrap_or((None, None, None));
    let request_ref = content_ref(&options.root, request_path)?;
    let result_ref = content_ref(&options.root, result_path)?;
    let trial_ref = content_ref(&options.root, trial_path)?;
    let grader_content_ref = grader_path
        .map(|path| content_ref(&options.root, path))
        .transpose()?;
    if let Some(expected) = options.grader_receipt_ref.as_deref() {
        if grader_content_ref.as_deref() != Some(expected) {
            bail!("grader receipt reference does not match grader digest");
        }
    }
    let grader_ref = if trial_status == "reliability_failure" {
        None
    } else {
        Some(
            options
                .grader_receipt_ref
                .clone()
                .or(grader_content_ref)
                .context("success or quality failure requires a grader receipt")?,
        )
    };
    let mut evidence_refs = vec![trial_ref.clone()];
    let mut transcript_ref = options
        .transcript_ref
        .clone()
        .map(|value| verified_content_ref(&options.root, db_path, "transcript_ref", value))
        .transpose()?;
    for evidence in &result.evidence {
        let expected = format!("sha256:{}@{}", evidence.sha256, evidence.path);
        let actual = verified_content_ref(&options.root, db_path, "evidence", expected)?;
        if evidence.kind == "transcript" {
            if transcript_ref
                .as_deref()
                .is_some_and(|expected| expected != actual)
            {
                bail!("Harbor transcript_ref does not match result transcript evidence");
            }
            transcript_ref = Some(actual.clone());
        }
        evidence_refs.push(actual);
    }
    let row_id = reconcile_identity(
        "row_id",
        [
            options.row_id.clone(),
            checked_string(request_payload, "row_id")?,
            checked_string(payload, "row_id")?,
            checked_string(&trial, "row_id")?,
            grader_identity_string(grader.as_ref(), "row_id"),
        ],
    )?;
    let cohort_id = reconcile_identity(
        "cohort_id",
        [
            options.cohort_id.clone(),
            checked_string(request_payload, "cohort_id")?,
            checked_string(payload, "cohort_id")?,
            checked_string(&trial, "cohort_id")?,
            grader_identity_string(grader.as_ref(), "cohort_id"),
        ],
    )?;
    let baseline_id = reconcile_identity(
        "baseline_id",
        [
            options.baseline_id.clone(),
            checked_string(request_payload, "baseline_id")?,
            checked_string(payload, "baseline_id")?,
            checked_string(&trial, "baseline_id")?,
            grader_identity_string(grader.as_ref(), "baseline_id"),
        ],
    )?;
    validate_selector_source(
        &cell_kind,
        "Harbor trial",
        [
            checked_string(&trial, "row_id")?.as_deref(),
            checked_string(&trial, "cohort_id")?.as_deref(),
            checked_string(&trial, "baseline_id")?.as_deref(),
        ],
        [
            row_id.as_deref(),
            cohort_id.as_deref(),
            baseline_id.as_deref(),
        ],
        trial_status == "reliability_failure",
    )?;
    if let Some(grader) = grader.as_ref() {
        validate_selector_source(
            &cell_kind,
            "grader receipt",
            [
                grader.row_id.as_deref(),
                grader.cohort_id.as_deref(),
                grader.baseline_id.as_deref(),
            ],
            [
                row_id.as_deref(),
                cohort_id.as_deref(),
                baseline_id.as_deref(),
            ],
            trial_status == "reliability_failure",
        )?;
    }
    let default_resolution_source = reconcile_identity(
        "default_resolution_source",
        [
            options.default_resolution_source.clone(),
            checked_string(request_payload, "default_resolution_source")?,
            checked_string(payload, "default_resolution_source")?,
            checked_string(&trial, "default_resolution_source")?,
        ],
    )?;
    let system_identity = reconcile_identity(
        "system_identity",
        [
            checked_string(request_payload, "system_identity")?,
            checked_string(payload, "system_identity")?,
            checked_string(&trial, "system_identity")?,
        ],
    )?;
    let in_count = result.usage.as_ref().and_then(|usage| usage.input_tokens);
    let cache_count = result.usage.as_ref().and_then(|usage| usage.cache_tokens);
    let out_count = result.usage.as_ref().and_then(|usage| usage.output_tokens);
    let receipt_base = CanonicalTaskReceipt {
        schema_version: HARBOR_TRIAL_RECEIPT_SCHEMA.to_string(),
        crucible_run_id,
        cell_id,
        cell_run_id,
        cell_kind,
        campaign_id,
        stage_manifest_digest,
        trial_id,
        source_cluster,
        task_id,
        dockerfile_digest,
        gateway_digest,
        gateway_dockerfile_digest,
        compose_digest,
        task_digest,
        comparison_task_digest,
        task_set_digest,
        task_set_size,
        retry_policy_digest,
        agent_kwargs_base_digest,
        row_id,
        cohort_id,
        baseline_id,
        profile_digest,
        grader_digest: grader
            .as_ref()
            .map(|value| format!("sha256:{}", value.grader_digest)),
        model_requested,
        effort_requested,
        composition_requested: composition_requested.clone(),
        agent_kwargs_digest,
        agent_allowed_hosts_digest,
        provider_route_resolved,
        provider_effort_resolved,
        response_model_attestation,
        response_effort_attestation,
        response_identity_verified,
        default_resolution_source,
        effort_source,
        harness: candidate.harness.clone(),
        harness_version: candidate.harness_version.clone(),
        composition: composition_requested
            .clone()
            .context("Harbor ingest requires composition")?,
        composition_digest,
        adapter_digest: request.adapter.digest.clone(),
        system_identity,
        context_digest,
        context_manifest_digest: Some(context_manifest_digest),
        context_pack_digest: Some(context_pack_digest),
        skill_digest,
        mcp_digest,
        tool_manifest_digest,
        network_mode,
        transport_network_mode,
        network_enforcement,
        task_network_enforcement,
        trial_status: trial_status.to_string(),
        failure_class,
        failure_stage,
        failure_code,
        failure_detail_ref: (trial_status == "reliability_failure")
            .then_some(failure_detail_ref)
            .flatten(),
        hard_pass: grader_hard_pass,
        task_points,
        input_tokens: in_count,
        cache_read_tokens: cache_count,
        cache_write_tokens: None,
        output_tokens: out_count,
        reasoning_tokens: None,
        provider_worker_cost_usd: result.usage.as_ref().and_then(|u| u.cost_usd),
        catalog_worker_cost_usd: None,
        grader_cost_usd: (trial_status != "reliability_failure")
            .then(|| grader.as_ref().and_then(|value| value.grader_cost_usd))
            .flatten(),
        startup_ms: None,
        ttft_ms: None,
        tool_ms: None,
        worker_wall_ms: result.usage.as_ref().map(|u| u.latency_ms),
        grader_ms: (trial_status != "reliability_failure")
            .then(|| grader.as_ref().and_then(|value| value.grader_ms))
            .flatten(),
        queue_ms: None,
        retry_ms: None,
        transport_retry_count: payload
            .and_then(|p| p.get("transport_retry_count"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        runner_exchange_request_ref: Some(request_ref.clone()),
        runner_exchange_result_ref: Some(result_ref.clone()),
        evidence_refs,
        transcript_ref,
        grader_receipt_ref: grader_ref,
    };
    let receipt = match trial_status {
        "success" | "quality_failure" => CanonicalTaskReceipt::from_grader(
            receipt_base,
            grader
                .as_ref()
                .context("quality receipt requires grader proof")?,
        )?,
        "reliability_failure" => {
            let failure = ReceiptFailure::parse(
                receipt_base.failure_class.as_deref(),
                receipt_base.failure_stage.as_deref(),
                receipt_base.failure_code.as_deref(),
                receipt_base.failure_detail_ref.clone(),
            )?;
            CanonicalTaskReceipt::reliability_failure(receipt_base, failure)?
        }
        other => bail!("unsupported Harbor trial status {other:?}"),
    };
    receipt.validate()?;
    Ok((
        request,
        result,
        PreparedHarborIngest {
            receipt,
            trial: trial.into_value(),
        },
    ))
}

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
    })
}

pub(super) fn observed_harbor_reasoning_effort(
    response_effort_attestation: Option<&str>,
    provider_effort_resolved: Option<&str>,
) -> Option<String> {
    response_effort_attestation
        .or(provider_effort_resolved)
        .map(str::to_owned)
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
            harbor_reliability_is_runtime(policy, retryable.unwrap_or(policy.retryable))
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
    crate::run_store::ledger::register_attempt(db_path, &registration)?;
    let mut persisted = None;
    let finalized = match crate::run_store::ledger::finalize_attempt_with(
        db_path,
        &registration,
        &outcome,
        &options.root,
        |tx| {
            let staged = crate::run_store::ledger::query_artifact_references(
                tx,
                &registration.identity.attempt_id,
            )?;
            persisted = Some(crate::run_store::persist_harbor_trial_tx(
                tx,
                &options.root,
                &staged,
                &request,
                &result,
                &prepared.receipt,
                &prepared.trial,
            )?);
            Ok(())
        },
    ) {
        Ok(finalized) => finalized,
        Err(error) => return Err(error.context("persisting direct Harbor result failed")),
    };
    let persisted = persisted.context("Harbor projection callback returned no result")?;
    let mut value = serde_json::to_value(persisted).context("serializing Harbor ingest receipt")?;
    value["attempt_id"] = Value::String(finalized.attempt_id);
    value["attempt_status"] = Value::String(finalized.status);
    value["attempt_outcome"] = Value::String(finalized.outcome);
    value["attempt_record_digest"] = Value::String(finalized.record_digest);
    value["attempt_reused"] = Value::Bool(finalized.reused);
    value["attempt_artifacts"] = serde_json::to_value(finalized.artifacts)?;
    Ok(value)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("parsing JSON {}", path.display()))
}

trait HarborIdentitySource {
    fn value(&self, key: &str) -> Option<&Value>;
    fn label(&self) -> &'static str;
}

impl HarborIdentitySource for Option<&serde_json::Map<String, Value>> {
    fn value(&self, key: &str) -> Option<&Value> {
        self.as_ref().and_then(|payload| payload.get(key))
    }

    fn label(&self) -> &'static str {
        "Harbor"
    }
}

impl HarborIdentitySource for &HarborTrialInput {
    fn value(&self, key: &str) -> Option<&Value> {
        HarborTrialInput::get(self, key)
    }

    fn label(&self) -> &'static str {
        "Harbor trial"
    }
}

fn checked_string<S: HarborIdentitySource>(source: S, key: &str) -> Result<Option<String>> {
    let Some(value) = source.value(key) else {
        return Ok(None);
    };
    let label = source.label();
    let value = value
        .as_str()
        .with_context(|| format!("{label} identity field {key} must be a string"))?;
    if value.trim().is_empty() {
        bail!("{label} identity field {key} must not be blank");
    }
    Ok(Some(value.to_string()))
}

fn checked_u64<S: HarborIdentitySource>(source: S, key: &str) -> Result<Option<u64>> {
    let Some(value) = source.value(key) else {
        return Ok(None);
    };
    let label = source.label();
    value
        .as_u64()
        .map(Some)
        .with_context(|| format!("{label} identity field {key} must be an unsigned integer"))
}
fn grader_identity_string(grader: Option<&GraderReceipt>, key: &str) -> Option<String> {
    let grader = grader?;
    match key {
        "row_id" => grader.row_id.clone(),
        "cohort_id" => grader.cohort_id.clone(),
        "baseline_id" => grader.baseline_id.clone(),
        _ => None,
    }
}

fn validate_selector_source(
    cell_kind: &str,
    source: &str,
    selectors: [Option<&str>; 3],
    expected: [Option<&str>; 3],
    reliability_failure: bool,
) -> Result<()> {
    let [row_id, cohort_id, baseline_id] = selectors;
    match cell_kind {
        "controlled" => {
            if row_id.is_none() || cohort_id.is_none() || baseline_id.is_some() {
                bail!("{source} must carry exactly controlled row_id/cohort_id");
            }
        }
        "native_default" => {
            if row_id.is_some()
                || cohort_id.is_some()
                || (!reliability_failure && baseline_id.is_none())
            {
                bail!("{source} must forbid row_id/cohort_id and carry baseline_id for quality outcomes");
            }
        }
        other => bail!("unsupported census cell_kind {other:?}"),
    }
    if selectors != expected {
        bail!("{source} selector identity does not match the bound cell");
    }
    Ok(())
}
fn reconcile<T: PartialEq>(
    field: &str,
    values: impl IntoIterator<Item = Option<T>>,
    contradiction: impl FnOnce(&str) -> String,
) -> Result<Option<T>> {
    let mut resolved = None;
    for value in values.into_iter().flatten() {
        if let Some(previous) = resolved.as_ref() {
            if previous != &value {
                bail!("{}", contradiction(field));
            }
        } else {
            resolved = Some(value);
        }
    }
    Ok(resolved)
}

pub(crate) fn canonical_task_set_digest(pairs: &[(String, String)]) -> Result<String> {
    let mut sorted = pairs.to_vec();
    sorted.sort();
    let normalized = sorted
        .into_iter()
        .map(|(task_id, comparison_task_digest)| {
            vec![
                Value::String(task_id),
                Value::String(
                    comparison_task_digest
                        .strip_prefix("sha256:")
                        .unwrap_or(&comparison_task_digest)
                        .to_string(),
                ),
            ]
        })
        .collect::<Vec<_>>();
    canonical_json_sha256(&normalized, "census task set")
}

fn canonical_agent_kwargs(value: Option<&Value>, base: bool) -> Result<String> {
    let mut kwargs = BTreeMap::new();
    if let Some(value) = value {
        let object = value
            .as_object()
            .context("Harbor agent_kwargs identity must be an object")?;
        for (key, value) in object {
            if base
                && matches!(
                    key.as_str(),
                    "composition" | "thinking" | "reasoning_effort"
                )
            {
                continue;
            }
            let value = value
                .as_str()
                .context("Harbor agent_kwargs identity values must be strings")?;
            if kwargs.insert(key.clone(), value.to_string()).is_some() {
                bail!("duplicate Harbor agent kwarg key {:?}", key);
            }
        }
    }
    canonical_json_sha256(&kwargs, "Harbor agent_kwargs")
}
pub(crate) fn canonical_agent_kwargs_digest(value: Option<&Value>) -> Result<String> {
    canonical_agent_kwargs(value, false)
}

pub(crate) fn canonical_agent_kwargs_base_digest(value: Option<&Value>) -> Result<String> {
    canonical_agent_kwargs(value, true)
}

pub(crate) fn validate_sorted_unique_harbor_hosts(
    hosts: &[String],
    error_message: &str,
) -> Result<()> {
    if hosts.windows(2).any(|pair| pair[0] >= pair[1]) {
        bail!("{error_message}");
    }
    Ok(())
}

pub(crate) fn canonical_agent_allowed_hosts_digest(value: Option<&Value>) -> Result<String> {
    let hosts = value
        .map(|value| {
            value
                .as_array()
                .context("Harbor agent_allowed_hosts identity must be an array")?
                .iter()
                .map(|host| {
                    host.as_str()
                        .map(str::to_string)
                        .context("Harbor agent_allowed_hosts values must be strings")
                })
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?
        .unwrap_or_default();
    validate_sorted_unique_harbor_hosts(
        &hosts,
        "Harbor agent_allowed_hosts identity must be sorted and unique",
    )?;
    canonical_json_sha256(&hosts, "Harbor agent_allowed_hosts")
}

pub(super) fn content_ref(root: &Path, path: &Path) -> Result<String> {
    let root = std::fs::canonicalize(root)
        .with_context(|| format!("canonicalizing {}", root.display()))?;
    let path = std::fs::canonicalize(path)
        .with_context(|| format!("canonicalizing {}", path.display()))?;
    let relative = path.strip_prefix(&root).with_context(|| {
        format!(
            "evidence {} escapes ingest root {}",
            path.display(),
            root.display()
        )
    })?;
    let digest = sha256_file(&path).with_context(|| format!("opening {}", path.display()))?;
    let relative = relative.to_string_lossy().replace('\\', "/");
    Ok(format!("sha256:{digest}@{relative}"))
}

fn verified_content_ref(root: &Path, db_path: &Path, field: &str, value: String) -> Result<String> {
    validate_content_ref(field, &value)?;
    let (_, relative) = value
        .split_once('@')
        .context("content reference is missing its relative path")?;
    let source = root.join(relative);
    if source.exists() {
        let actual = content_ref(root, &source)?;
        if actual != value {
            bail!("Harbor {field} does not match the referenced file digest");
        }
        return Ok(value);
    }
    let digest = value
        .strip_prefix("sha256:")
        .and_then(|value| value.split_once('@'))
        .map(|(digest, _)| digest)
        .context("content reference is missing its digest")?;
    let uri = format!("cas://sha256/{digest}");
    crate::run_store::ledger::resolve_artifact_uri(
        db_path,
        &crate::run_store::ledger::artifacts_root(db_path),
        &uri,
    )
    .with_context(|| format!("Harbor {field} source is absent and indexed CAS is unavailable"))?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn direct_fixture() -> (
        RunnerExchangeRequest,
        RunnerExchangeResult,
        CanonicalTaskReceipt,
    ) {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("runner-exchange-census");
        let options = HarborIngestOptions {
            root: root.clone(),
            ..HarborIngestOptions::default()
        };
        let (request, result, prepared) = prepare_harbor_ingest(
            &root.join("request.json"),
            &root.join("result.json"),
            &root.join("trial.json"),
            Some(&root.join("grader.json")),
            &options,
            &root.join("direct-status-tests.sqlite"),
        )
        .expect("valid Harbor census fixture");
        (request, result, prepared.receipt)
    }

    #[test]
    fn direct_harbor_runtime_reliability_is_failed() {
        let (request, mut result, mut receipt) = direct_fixture();
        receipt.trial_status = "reliability_failure".to_string();
        receipt.failure_class = Some("harness".to_string());
        receipt.failure_stage = Some("run".to_string());
        receipt.failure_code = Some("harbor_execution_failed".to_string());
        result.error = Some(crucible_core::ExchangeError {
            code: "harbor_execution_failed".to_string(),
            message: "Harbor execution failed".to_string(),
            retryable: true,
            detail: serde_json::Value::Null,
        });

        let outcome = direct_harbor_outcome(&request, &result, &receipt, Vec::new());
        assert_eq!(outcome.status, "failed");
        assert_eq!(outcome.failure_class.as_deref(), Some("harness"));
        assert_eq!(
            outcome.failure_code.as_deref(),
            Some("harbor_execution_failed")
        );
        assert_eq!(outcome.retryable, Some(true));
    }

    #[test]
    fn direct_harbor_non_runtime_reliability_is_invalid() {
        let (request, mut result, mut receipt) = direct_fixture();
        receipt.trial_status = "reliability_failure".to_string();
        receipt.failure_class = Some("scope".to_string());
        receipt.failure_stage = Some("collect".to_string());
        receipt.failure_code = Some("confinement_violation".to_string());
        result.error = Some(crucible_core::ExchangeError {
            code: "confinement_violation".to_string(),
            message: "Harbor confinement violation".to_string(),
            retryable: false,
            detail: serde_json::Value::Null,
        });

        let outcome = direct_harbor_outcome(&request, &result, &receipt, Vec::new());
        assert_eq!(outcome.status, "invalid");
        assert_eq!(outcome.failure_class.as_deref(), Some("scope"));
        assert_eq!(
            outcome.failure_code.as_deref(),
            Some("confinement_violation")
        );
        assert_eq!(outcome.retryable, Some(false));
    }
}
