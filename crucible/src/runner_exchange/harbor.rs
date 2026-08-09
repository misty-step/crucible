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

#[derive(Debug, Default)]
struct HarborIdentityAggregate;
impl HarborIdentityAggregate {
    fn resolve(
        &self,
        field: &str,
        values: impl IntoIterator<Item = Option<String>>,
    ) -> Result<Option<String>> {
        reconcile_identity(field, values)
    }
}
fn classify_infrastructure_error(
    status: ExchangeStatus,
    code: Option<&str>,
) -> Option<(&'static str, &'static str)> {
    let code = code.unwrap_or_default();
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
    if code.contains("sandbox") {
        return Some(("harness", "launch"));
    }
    if status == ExchangeStatus::Refused {
        return Some(("route", "launch"));
    }
    None
}
fn classify_canonical_reliability(code: &str) -> Option<(&'static str, &'static str)> {
    harbor_reliability_policy(code)?;
    if code.starts_with("provider_") {
        Some(("provider", "run"))
    } else if matches!(code, "adapter_timeout" | "harbor_timeout") {
        Some(("timeout", "run"))
    } else if code.starts_with("verifier_") {
        Some(("harness", "grade"))
    } else if matches!(
        code,
        "harbor_job_setup_failed" | "harbor_spawn_failed" | "harbor_command_invalid"
    ) {
        Some(("harness", "launch"))
    } else if code == "harbor_execution_failed" {
        Some(("harness", "run"))
    } else if code.starts_with("harbor_") {
        Some(("harness", "collect"))
    } else {
        None
    }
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
) -> Result<(
    RunnerExchangeRequest,
    RunnerExchangeResult,
    PreparedHarborIngest,
)> {
    let request: RunnerExchangeRequest = read_json(request_path)?;
    let result: RunnerExchangeResult = read_json(result_path)?;
    let identity = HarborIdentityAggregate;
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
        checked_trial_string(&trial, "task_id")?.context("Harbor ingest requires trial task_id")?;
    if trial_task_id != task_id {
        bail!("Harbor trial task_id does not match exchange task identity");
    }
    let payload = result.adapter_payload.as_object();
    let request_payload = request.adapter_payload.as_object();
    let normalized_request_failure = normalized_failure_fields(request_payload)?;
    let normalized_result_failure = normalized_failure_fields(payload)?;
    let failure_detail_ref = reconcile_identity(
        "failure_detail_ref",
        [
            checked_payload_string(request_payload, "failure_detail_ref")?,
            checked_payload_string(payload, "failure_detail_ref")?,
        ],
    )?
    .map(|value| verified_content_ref(&options.root, "failure_detail_ref", value))
    .transpose()?;
    let trial_id = identity
        .resolve(
            "trial_id",
            [
                options.trial_id.clone(),
                checked_payload_string(request_payload, "trial_id")?,
                checked_payload_string(payload, "trial_id")?,
                checked_trial_string(&trial, "trial_id")?,
            ],
        )?
        .context("Harbor ingest requires trial_id")?;
    let campaign_id = identity
        .resolve(
            "campaign_id",
            [
                options.campaign_id.clone(),
                checked_payload_string(request_payload, "campaign_id")?,
                checked_payload_string(payload, "campaign_id")?,
                checked_trial_string(&trial, "campaign_id")?,
            ],
        )?
        .context("Harbor ingest requires campaign_id")?;
    let stage_manifest_digest = identity
        .resolve(
            "stage_manifest_digest",
            [
                options.stage_manifest_digest.clone(),
                checked_payload_string(request_payload, "stage_manifest_digest")?,
                checked_payload_string(payload, "stage_manifest_digest")?,
                checked_trial_string(&trial, "stage_manifest_digest")?,
            ],
        )?
        .context("Harbor ingest requires stage_manifest_digest")?;
    let crucible_run_id = identity
        .resolve(
            "crucible_run_id",
            [
                options.crucible_run_id.clone(),
                checked_payload_string(request_payload, "crucible_run_id")?,
                checked_payload_string(payload, "crucible_run_id")?,
                checked_trial_string(&trial, "crucible_run_id")?,
            ],
        )?
        .context("Harbor ingest requires crucible_run_id")?;
    let source_cluster = identity
        .resolve(
            "source_cluster",
            [
                options.source_cluster.clone(),
                checked_payload_string(request_payload, "source_cluster")?,
                checked_payload_string(payload, "source_cluster")?,
                checked_trial_string(&trial, "source_cluster")?,
            ],
        )?
        .context("Harbor ingest requires source_cluster")?;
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
    let cell_kind = identity
        .resolve(
            "cell_kind",
            [
                options.cell_kind.clone(),
                checked_payload_string(request_payload, "cell_kind")?,
                checked_payload_string(payload, "cell_kind")?,
                checked_trial_string(&trial, "cell_kind")?,
            ],
        )?
        .context("Harbor ingest requires cell_kind")?;
    let profile_digest = identity
        .resolve(
            "profile_digest",
            [
                options.profile_digest.clone(),
                checked_payload_string(request_payload, "profile_digest")?,
                checked_payload_string(payload, "profile_digest")?,
                checked_trial_string(&trial, "profile_digest")?,
            ],
        )?
        .context("Harbor ingest requires profile_digest")?;
    let task_digest = identity
        .resolve(
            "task_digest",
            [
                options.task_digest.clone(),
                checked_payload_string(request_payload, "task_digest")?,
                checked_payload_string(payload, "task_digest")?,
                checked_trial_string(&trial, "task_digest")?,
            ],
        )?
        .context("Harbor ingest requires task_digest")?;
    let comparison_task_digest = identity
        .resolve(
            "comparison_task_digest",
            [
                options.comparison_task_digest.clone(),
                checked_payload_string(request_payload, "comparison_task_digest")?,
                checked_payload_string(payload, "comparison_task_digest")?,
                checked_trial_string(&trial, "comparison_task_digest")?,
            ],
        )?
        .context("Harbor ingest requires comparison_task_digest")?;
    let dockerfile_digest = identity
        .resolve(
            "dockerfile_digest",
            [
                checked_payload_string(request_payload, "dockerfile_digest")?,
                checked_payload_string(payload, "dockerfile_digest")?,
                Some(
                    checked_trial_string(&trial, "dockerfile_digest")?
                        .context("Harbor ingest requires trial dockerfile_digest")?,
                ),
            ],
        )?
        .context("Harbor ingest requires dockerfile_digest")?;
    let gateway_digest = identity
        .resolve(
            "gateway_digest",
            [
                checked_payload_string(request_payload, "gateway_digest")?,
                checked_payload_string(payload, "gateway_digest")?,
                Some(
                    checked_trial_string(&trial, "gateway_digest")?
                        .context("Harbor ingest requires trial gateway_digest")?,
                ),
            ],
        )?
        .context("Harbor ingest requires gateway_digest")?;
    let gateway_dockerfile_digest = identity
        .resolve(
            "gateway_dockerfile_digest",
            [
                checked_payload_string(request_payload, "gateway_dockerfile_digest")?,
                checked_payload_string(payload, "gateway_dockerfile_digest")?,
                Some(
                    checked_trial_string(&trial, "gateway_dockerfile_digest")?
                        .context("Harbor ingest requires trial gateway_dockerfile_digest")?,
                ),
            ],
        )?
        .context("Harbor ingest requires gateway_dockerfile_digest")?;
    let compose_digest = identity
        .resolve(
            "compose_digest",
            [
                checked_payload_string(request_payload, "compose_digest")?,
                checked_payload_string(payload, "compose_digest")?,
                Some(
                    checked_trial_string(&trial, "compose_digest")?
                        .context("Harbor ingest requires trial compose_digest")?,
                ),
            ],
        )?
        .context("Harbor ingest requires compose_digest")?;
    let cell_id = identity
        .resolve(
            "cell_id",
            [
                options.cell_id.clone(),
                checked_payload_string(request_payload, "cell_id")?,
                checked_payload_string(payload, "cell_id")?,
                checked_trial_string(&trial, "cell_id")?,
            ],
        )?
        .context("Harbor ingest requires cell_id")?;
    let cell_run_id = identity
        .resolve(
            "cell_run_id",
            [
                options.cell_run_id.clone(),
                checked_payload_string(request_payload, "cell_run_id")?,
                checked_payload_string(payload, "cell_run_id")?,
                checked_trial_string(&trial, "cell_run_id")?,
            ],
        )?
        .context("Harbor ingest requires cell_run_id")?;
    let task_set_digest = identity
        .resolve(
            "task_set_digest",
            [
                options.task_set_digest.clone(),
                checked_payload_string(request_payload, "task_set_digest")?,
                checked_payload_string(payload, "task_set_digest")?,
                checked_trial_string(&trial, "task_set_digest")?,
            ],
        )?
        .context("Harbor ingest requires task_set_digest")?;
    let task_set_size = reconcile_u64(
        "task_set_size",
        [
            options.task_set_size,
            checked_payload_u64(request_payload, "task_set_size")?,
            checked_payload_u64(payload, "task_set_size")?,
            checked_trial_u64(&trial, "task_set_size")?,
        ],
    )?
    .context("Harbor ingest requires task_set_size")?;
    let retry_policy_digest = identity
        .resolve(
            "retry_policy_digest",
            [
                options.retry_policy_digest.clone(),
                checked_payload_string(request_payload, "retry_policy_digest")?,
                checked_payload_string(payload, "retry_policy_digest")?,
                checked_trial_string(&trial, "retry_policy_digest")?,
            ],
        )?
        .context("Harbor ingest requires retry_policy_digest")?;
    let candidate = &request.candidate;
    let model_requested = candidate
        .model
        .as_ref()
        .map(|m| format!("{}/{}", m.provider, m.name));
    let effort_requested = candidate.reasoning_effort.clone();
    let composition_requested = identity.resolve(
        "composition",
        [
            options.composition.clone(),
            checked_payload_string(request_payload, "composition")?,
            checked_payload_string(payload, "composition")?,
            checked_trial_string(&trial, "composition")?,
        ],
    )?;
    let agent_kwargs_value = reconcile_payload_value(
        "agent_kwargs",
        [
            request_payload
                .and_then(|map| map.get("agent_kwargs"))
                .cloned(),
            payload.and_then(|map| map.get("agent_kwargs")).cloned(),
        ],
    )?;
    let agent_allowed_hosts_value = reconcile_payload_value(
        "agent_allowed_hosts",
        [
            request_payload
                .and_then(|map| map.get("agent_allowed_hosts"))
                .cloned(),
            payload
                .and_then(|map| map.get("agent_allowed_hosts"))
                .cloned(),
        ],
    )?;
    let declared_agent_kwargs_digest = identity.resolve(
        "agent_kwargs_digest",
        [
            checked_payload_string(request_payload, "agent_kwargs_digest")?,
            checked_payload_string(payload, "agent_kwargs_digest")?,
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
    let declared_agent_allowed_hosts_digest = identity.resolve(
        "agent_allowed_hosts_digest",
        [
            checked_payload_string(request_payload, "agent_allowed_hosts_digest")?,
            checked_payload_string(payload, "agent_allowed_hosts_digest")?,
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
    let declared_agent_kwargs_base_digest = identity.resolve(
        "agent_kwargs_base_digest",
        [
            options.agent_kwargs_base_digest.clone(),
            checked_payload_string(request_payload, "agent_kwargs_base_digest")?,
            checked_payload_string(payload, "agent_kwargs_base_digest")?,
            checked_trial_string(&trial, "agent_kwargs_base_digest")?,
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
    let provider_route_resolved = identity.resolve(
        "provider_route_resolved",
        [
            checked_payload_string(request_payload, "provider_route_resolved")?,
            checked_payload_string(payload, "provider_route_resolved")?,
        ],
    )?;
    let provider_effort_resolved = identity.resolve(
        "provider_effort_resolved",
        [
            checked_payload_string(request_payload, "provider_effort_resolved")?,
            checked_payload_string(payload, "provider_effort_resolved")?,
        ],
    )?;
    let response_model_attestation = result.provenance.response_model.clone();
    let response_effort_attestation =
        checked_payload_string(payload, "response_effort_attestation")?;
    let effort_source = checked_payload_string(payload, "effort_source")?;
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
    let composition_digest = identity
        .resolve(
            "composition_digest",
            [
                options.composition_digest.clone(),
                checked_payload_string(request_payload, "composition_digest")?,
                checked_payload_string(payload, "composition_digest")?,
                checked_trial_string(&trial, "composition_digest")?,
            ],
        )?
        .context("Harbor ingest requires composition_digest")?;
    let context_digest = identity
        .resolve(
            "context_digest",
            [
                options.context_digest.clone(),
                checked_payload_string(request_payload, "context_digest")?,
                checked_payload_string(payload, "context_digest")?,
                checked_trial_string(&trial, "context_digest")?,
            ],
        )?
        .context("Harbor ingest requires context_digest")?;
    let context_manifest_digest = identity
        .resolve(
            "context_manifest_digest",
            [
                checked_payload_string(request_payload, "context_manifest_digest")?,
                checked_payload_string(payload, "context_manifest_digest")?,
                checked_trial_string(&trial, "context_manifest_digest")?,
            ],
        )?
        .context("Harbor ingest requires context_manifest_digest")?;
    let context_pack_digest = identity
        .resolve(
            "context_pack_digest",
            [
                checked_payload_string(request_payload, "context_pack_digest")?,
                checked_payload_string(payload, "context_pack_digest")?,
                checked_trial_string(&trial, "context_pack_digest")?,
            ],
        )?
        .context("Harbor ingest requires context_pack_digest")?;
    let skill_digest = identity
        .resolve(
            "skill_digest",
            [
                options.skill_digest.clone(),
                checked_payload_string(request_payload, "skill_digest")?,
                checked_payload_string(payload, "skill_digest")?,
                checked_trial_string(&trial, "skill_digest")?,
            ],
        )?
        .context("Harbor ingest requires skill_digest")?;
    let mcp_digest = identity
        .resolve(
            "mcp_digest",
            [
                options.mcp_digest.clone(),
                checked_payload_string(request_payload, "mcp_digest")?,
                checked_payload_string(payload, "mcp_digest")?,
                checked_trial_string(&trial, "mcp_digest")?,
            ],
        )?
        .context("Harbor ingest requires mcp_digest")?;
    let tool_manifest_digest = identity.resolve(
        "tool_manifest_digest",
        [
            options.tool_manifest_digest.clone(),
            checked_payload_string(request_payload, "tool_manifest_digest")?,
            checked_payload_string(payload, "tool_manifest_digest")?,
            checked_trial_string(&trial, "tool_manifest_digest")?,
        ],
    )?;
    let network_mode = identity
        .resolve(
            "network_mode",
            [
                checked_payload_string(request_payload, "network_mode")?,
                checked_payload_string(payload, "network_mode")?,
                checked_trial_string(&trial, "network_mode")?,
            ],
        )?
        .context("Harbor ingest requires network_mode")?;
    let transport_network_mode = identity
        .resolve(
            "transport_network_mode",
            [
                checked_payload_string(request_payload, "transport_network_mode")?,
                checked_payload_string(payload, "transport_network_mode")?,
                checked_trial_string(&trial, "transport_network_mode")?,
            ],
        )?
        .context("Harbor ingest requires transport_network_mode")?;
    let network_enforcement = identity
        .resolve(
            "network_enforcement",
            [
                checked_payload_string(request_payload, "network_enforcement")?,
                checked_payload_string(payload, "network_enforcement")?,
                checked_trial_string(&trial, "network_enforcement")?,
            ],
        )?
        .context("Harbor ingest requires network_enforcement")?;
    let task_network_enforcement = identity
        .resolve(
            "task_network_enforcement",
            [
                checked_payload_string(request_payload, "task_network_enforcement")?,
                checked_payload_string(payload, "task_network_enforcement")?,
                checked_trial_string(&trial, "task_network_enforcement")?,
            ],
        )?
        .context("Harbor ingest requires task_network_enforcement")?;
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
        Some(("fallback", "fallback_detected"))
    } else if turns.is_some_and(|count| count > 12) {
        Some(("timeout", "max_turns_exceeded"))
    } else if scope_violation {
        Some(("scope", "confinement_violation"))
    } else if harbor_exception {
        let failure = harbor_reliability.context("Harbor exception lacks reliability detail")?;
        let (class, _) = classify_canonical_reliability(failure.code)
            .context("Harbor exception has an unsupported reliability code")?;
        Some((class, failure.code))
    } else if trial_failure.is_some() {
        None
    } else if result.status == ExchangeStatus::Success && harbor_reliability.is_some() {
        let failure =
            harbor_reliability.context("Harbor reward failure lacks reliability detail")?;
        Some(("harness", failure.code))
    } else if result.status == ExchangeStatus::Success && response_identity_verified != Some(true) {
        Some(("receipt", "response_identity_unverified"))
    } else if let Some(error) = result.error.as_ref() {
        let class = if let Some((class, _)) = classify_canonical_reliability(&error.code) {
            class
        } else if error.code.contains("fallback") {
            "fallback"
        } else if error.code.contains("timeout") {
            "timeout"
        } else if error.code.contains("identity") {
            "receipt"
        } else if error.code.starts_with("verifier_")
            || error.code.starts_with("grader_")
            || error.code.starts_with("harbor_")
            || error.code.starts_with("adapter_")
        {
            "harness"
        } else {
            "provider"
        };
        Some((class, error.code.as_str()))
    } else if result.status != ExchangeStatus::Success {
        Some(("provider", "exchange_non_success"))
    } else {
        None
    };
    let explicit_failure = reconcile_failure_projections([
        exchange_infrastructure_failure,
        trial_failure,
        normalized_request_failure,
        normalized_result_failure,
    ])?;
    let reliability_failure = explicit_failure.or_else(|| {
        derived_reliability.map(|(class, code)| {
            let stage = classify_canonical_reliability(code)
                .map(|(_, stage)| stage)
                .unwrap_or_else(|| {
                    if code.starts_with("verifier_") || code.starts_with("grader_") {
                        "grade"
                    } else {
                        "collect"
                    }
                });
            (class.to_string(), stage.to_string(), code.to_string())
        })
    });
    if let Some((class, stage, code)) = reliability_failure.as_ref() {
        if let Some((expected_class, expected_stage)) = classify_canonical_reliability(code) {
            if class.as_str() != expected_class || stage.as_str() != expected_stage {
                bail!(
                    "Harbor reliability envelope contradicts canonical code {code:?}: expected {expected_class}/{expected_stage}, got {class}/{stage}"
                );
            }
            if let Some(error) = result.error.as_ref() {
                let (_, expected_retryable) = harbor_reliability_policy(code)
                    .expect("canonical Harbor reliability classification has a policy");
                if error.retryable != expected_retryable {
                    bail!(
                        "Harbor exchange error retryable contradicts canonical code {code:?}: expected {expected_retryable}, got {}",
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
        .map(|value| verified_content_ref(&options.root, "transcript_ref", value))
        .transpose()?;
    for evidence in &result.evidence {
        let actual = content_ref(&options.root, &options.root.join(&evidence.path))?;
        let expected = format!("sha256:{}@{}", evidence.sha256, evidence.path);
        if actual != expected {
            bail!("Harbor evidence digest mismatch for {}", evidence.path);
        }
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
    let row_id = identity.resolve(
        "row_id",
        [
            options.row_id.clone(),
            checked_payload_string(request_payload, "row_id")?,
            checked_payload_string(payload, "row_id")?,
            checked_trial_string(&trial, "row_id")?,
            grader_identity_string(grader.as_ref(), "row_id"),
        ],
    )?;
    let cohort_id = identity.resolve(
        "cohort_id",
        [
            options.cohort_id.clone(),
            checked_payload_string(request_payload, "cohort_id")?,
            checked_payload_string(payload, "cohort_id")?,
            checked_trial_string(&trial, "cohort_id")?,
            grader_identity_string(grader.as_ref(), "cohort_id"),
        ],
    )?;
    let baseline_id = identity.resolve(
        "baseline_id",
        [
            options.baseline_id.clone(),
            checked_payload_string(request_payload, "baseline_id")?,
            checked_payload_string(payload, "baseline_id")?,
            checked_trial_string(&trial, "baseline_id")?,
            grader_identity_string(grader.as_ref(), "baseline_id"),
        ],
    )?;
    validate_selector_source(
        &cell_kind,
        "Harbor trial",
        [
            checked_trial_string(&trial, "row_id")?.as_deref(),
            checked_trial_string(&trial, "cohort_id")?.as_deref(),
            checked_trial_string(&trial, "baseline_id")?.as_deref(),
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
    let default_resolution_source = identity.resolve(
        "default_resolution_source",
        [
            options.default_resolution_source.clone(),
            checked_payload_string(request_payload, "default_resolution_source")?,
            checked_payload_string(payload, "default_resolution_source")?,
            checked_trial_string(&trial, "default_resolution_source")?,
        ],
    )?;
    let system_identity = identity.resolve(
        "system_identity",
        [
            checked_payload_string(request_payload, "system_identity")?,
            checked_payload_string(payload, "system_identity")?,
            checked_trial_string(&trial, "system_identity")?,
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
        "success" => CanonicalTaskReceipt::success(
            receipt_base,
            grader
                .as_ref()
                .context("success receipt requires grader proof")?,
        )?,
        "quality_failure" => CanonicalTaskReceipt::quality_failure(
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

pub(crate) fn ingest_harbor_files(
    request_path: &Path,
    result_path: &Path,
    trial_path: &Path,
    grader_path: Option<&Path>,
    options: &HarborIngestOptions,
    db_path: &Path,
) -> Result<Value> {
    let (request, result, prepared) =
        prepare_harbor_ingest(request_path, result_path, trial_path, grader_path, options)?;
    let persisted = crate::run_store::persist_harbor_trial(
        db_path,
        &options.root,
        &request,
        &result,
        &prepared.receipt,
        &prepared.trial,
    )?;
    serde_json::to_value(persisted).context("serializing Harbor ingest receipt")
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("parsing JSON {}", path.display()))
}

pub(super) fn checked_payload_string(
    payload: Option<&serde_json::Map<String, Value>>,
    key: &str,
) -> Result<Option<String>> {
    let Some(payload) = payload else {
        return Ok(None);
    };
    let Some(value) = payload.get(key) else {
        return Ok(None);
    };
    let value = value
        .as_str()
        .with_context(|| format!("Harbor identity field {key} must be a string"))?;
    if value.trim().is_empty() {
        bail!("Harbor identity field {key} must not be blank");
    }
    Ok(Some(value.to_string()))
}

fn checked_trial_string(trial: &HarborTrialInput, key: &str) -> Result<Option<String>> {
    let Some(value) = trial.get(key) else {
        return Ok(None);
    };
    let value = value
        .as_str()
        .with_context(|| format!("Harbor trial identity field {key} must be a string"))?;
    if value.trim().is_empty() {
        bail!("Harbor trial identity field {key} must not be blank");
    }
    Ok(Some(value.to_string()))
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

fn checked_payload_u64(
    payload: Option<&serde_json::Map<String, Value>>,
    key: &str,
) -> Result<Option<u64>> {
    let Some(payload) = payload else {
        return Ok(None);
    };
    let Some(value) = payload.get(key) else {
        return Ok(None);
    };
    value
        .as_u64()
        .map(Some)
        .with_context(|| format!("Harbor identity field {key} must be an unsigned integer"))
}

fn checked_trial_u64(trial: &HarborTrialInput, key: &str) -> Result<Option<u64>> {
    trial
        .get(key)
        .map(|value| {
            value.as_u64().with_context(|| {
                format!("Harbor trial identity field {key} must be an unsigned integer")
            })
        })
        .transpose()
}

fn reconcile_u64(
    field: &str,
    values: impl IntoIterator<Item = Option<u64>>,
) -> Result<Option<u64>> {
    let mut resolved = None;
    for value in values.into_iter().flatten() {
        if let Some(previous) = resolved {
            if previous != value {
                bail!("Harbor identity field {field} is contradictory");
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
    let value = sorted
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
    let bytes = serde_json::to_vec(&value).context("serializing canonical census task set")?;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    Ok(format!("sha256:{:x}", hasher.finalize()))
}

pub(super) fn reconcile_identity(
    field: &str,
    values: impl IntoIterator<Item = Option<String>>,
) -> Result<Option<String>> {
    let mut resolved = None;
    for value in values.into_iter().flatten() {
        if let Some(previous) = resolved.as_deref() {
            if previous != value {
                bail!("Harbor identity field {field} is contradictory");
            }
        } else {
            resolved = Some(value);
        }
    }
    Ok(resolved)
}

fn reconcile_failure_projections(
    values: impl IntoIterator<Item = Option<(String, String, String)>>,
) -> Result<Option<(String, String, String)>> {
    let mut resolved = None;
    for value in values.into_iter().flatten() {
        if let Some(previous) = resolved.as_ref() {
            if previous != &value {
                bail!("Harbor failure projections are contradictory");
            }
        } else {
            resolved = Some(value);
        }
    }
    Ok(resolved)
}

pub(super) fn reconcile_payload_value(
    field: &str,
    values: impl IntoIterator<Item = Option<Value>>,
) -> Result<Option<Value>> {
    let mut resolved = None;
    for value in values.into_iter().flatten() {
        if let Some(previous) = resolved.as_ref() {
            if previous != &value {
                bail!("Harbor payload field {field} is contradictory");
            }
        } else {
            resolved = Some(value);
        }
    }
    Ok(resolved)
}

pub(crate) fn canonical_agent_kwargs_digest(value: Option<&Value>) -> Result<String> {
    let mut kwargs = BTreeMap::new();
    if let Some(value) = value {
        let object = value
            .as_object()
            .context("Harbor agent_kwargs identity must be an object")?;
        for (key, value) in object {
            let value = value
                .as_str()
                .context("Harbor agent_kwargs identity values must be strings")?;
            if kwargs.insert(key.clone(), value.to_string()).is_some() {
                bail!("duplicate Harbor agent kwarg key {:?}", key);
            }
        }
    }
    let bytes = serde_json::to_vec(&kwargs).context("serializing canonical Harbor agent_kwargs")?;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    Ok(format!("sha256:{:x}", hasher.finalize()))
}
pub(crate) fn canonical_agent_kwargs_base_digest(value: Option<&Value>) -> Result<String> {
    let mut kwargs = BTreeMap::new();
    if let Some(value) = value {
        let object = value
            .as_object()
            .context("Harbor agent_kwargs identity must be an object")?;
        for (key, value) in object {
            if matches!(
                key.as_str(),
                "composition" | "thinking" | "reasoning_effort"
            ) {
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
    let bytes =
        serde_json::to_vec(&kwargs).context("serializing canonical Harbor base agent_kwargs")?;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    Ok(format!("sha256:{:x}", hasher.finalize()))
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
    if hosts.windows(2).any(|pair| pair[0] >= pair[1]) {
        bail!("Harbor agent_allowed_hosts identity must be sorted and unique");
    }
    let bytes =
        serde_json::to_vec(&hosts).context("serializing canonical Harbor agent_allowed_hosts")?;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    Ok(format!("sha256:{:x}", hasher.finalize()))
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
fn verified_content_ref(root: &Path, field: &str, value: String) -> Result<String> {
    validate_content_ref(field, &value)?;
    let (_, relative) = value
        .split_once('@')
        .context("content reference is missing its relative path")?;
    let actual = content_ref(root, &root.join(relative))?;
    if actual != value {
        bail!("Harbor {field} does not match the referenced file digest");
    }
    Ok(value)
}
