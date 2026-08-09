use super::*;
/// Canonical normal receipt for one model-harness census task.
pub(crate) const CENSUS_TRIAL_RECEIPT_SCHEMA: &str = "harness_census.trial_receipt.v1";

const FAILURE_CLASSES: &[&str] = &[
    "route",
    "effort",
    "provider",
    "harness",
    "composition",
    "transport",
    "timeout",
    "fallback",
    "transcript",
    "scope",
    "receipt",
];
const FAILURE_STAGES: &[&str] = &["launch", "run", "collect", "grade", "persist"];

pub(super) fn is_lower_snake_token(value: &str) -> bool {
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() {
        return false;
    }
    let mut previous_underscore = false;
    for byte in bytes {
        if byte.is_ascii_lowercase() || byte.is_ascii_digit() {
            previous_underscore = false;
        } else if byte == b'_' && !previous_underscore {
            previous_underscore = true;
        } else {
            return false;
        }
    }
    !previous_underscore
}
fn is_hex_len(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(super) fn normalized_failure_fields(
    payload: Option<&serde_json::Map<String, Value>>,
) -> Result<Option<(String, String, String)>> {
    let values = ["failure_class", "failure_stage", "failure_code"]
        .map(|key| payload.and_then(|map| map.get(key)));
    if values.iter().all(Option::is_none) {
        return Ok(None);
    }
    if values.iter().any(Option::is_none) {
        bail!("Harbor exchange failure fields require class, stage, and code");
    }
    let class = values[0]
        .and_then(Value::as_str)
        .context("Harbor exchange failure_class must be a string")?;
    let stage = values[1]
        .and_then(Value::as_str)
        .context("Harbor exchange failure_stage must be a string")?;
    let code = values[2]
        .and_then(Value::as_str)
        .context("Harbor exchange failure_code must be a string")?;
    if !FAILURE_CLASSES.contains(&class) {
        bail!("unsupported Harbor exchange failure_class {:?}", class);
    }
    if !FAILURE_STAGES.contains(&stage) {
        bail!("unsupported Harbor exchange failure_stage {:?}", stage);
    }
    if !is_lower_snake_token(code) {
        bail!("Harbor exchange failure_code must be a lower_snake_case token");
    }
    Ok(Some((
        class.to_string(),
        stage.to_string(),
        code.to_string(),
    )))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CellKind {
    Controlled,
    NativeDefault,
}
impl CellKind {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "controlled" => Ok(Self::Controlled),
            "native_default" => Ok(Self::NativeDefault),
            other => bail!("unsupported census cell_kind {other:?}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrialStatus {
    Success,
    QualityFailure,
    ReliabilityFailure,
}
impl TrialStatus {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "success" => Ok(Self::Success),
            "quality_failure" => Ok(Self::QualityFailure),
            "reliability_failure" => Ok(Self::ReliabilityFailure),
            other => bail!("unsupported census trial_status {other:?}"),
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::QualityFailure => "quality_failure",
            Self::ReliabilityFailure => "reliability_failure",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureClass {
    Route,
    Effort,
    Provider,
    Harness,
    Composition,
    Transport,
    Timeout,
    Fallback,
    Transcript,
    Scope,
    Receipt,
}
impl FailureClass {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "route" => Ok(Self::Route),
            "effort" => Ok(Self::Effort),
            "provider" => Ok(Self::Provider),
            "harness" => Ok(Self::Harness),
            "composition" => Ok(Self::Composition),
            "transport" => Ok(Self::Transport),
            "timeout" => Ok(Self::Timeout),
            "fallback" => Ok(Self::Fallback),
            "transcript" => Ok(Self::Transcript),
            "scope" => Ok(Self::Scope),
            "receipt" => Ok(Self::Receipt),
            other => bail!("unsupported Harbor exchange failure_class {other:?}"),
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::Route => "route",
            Self::Effort => "effort",
            Self::Provider => "provider",
            Self::Harness => "harness",
            Self::Composition => "composition",
            Self::Transport => "transport",
            Self::Timeout => "timeout",
            Self::Fallback => "fallback",
            Self::Transcript => "transcript",
            Self::Scope => "scope",
            Self::Receipt => "receipt",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureStage {
    Launch,
    Run,
    Collect,
    Grade,
    Persist,
}
impl FailureStage {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "launch" => Ok(Self::Launch),
            "run" => Ok(Self::Run),
            "collect" => Ok(Self::Collect),
            "grade" => Ok(Self::Grade),
            "persist" => Ok(Self::Persist),
            other => bail!("unsupported Harbor exchange failure_stage {other:?}"),
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::Launch => "launch",
            Self::Run => "run",
            Self::Collect => "collect",
            Self::Grade => "grade",
            Self::Persist => "persist",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ReceiptFailure {
    pub class: FailureClass,
    pub stage: FailureStage,
    pub code: String,
    pub detail_ref: Option<String>,
}
impl ReceiptFailure {
    pub(crate) fn parse(
        class: Option<&str>,
        stage: Option<&str>,
        code: Option<&str>,
        detail_ref: Option<String>,
    ) -> Result<Self> {
        let class = FailureClass::parse(class.context("reliability failure missing class")?)?;
        let stage = FailureStage::parse(stage.context("reliability failure missing stage")?)?;
        let code = code.context("reliability failure missing code")?;
        if !is_lower_snake_token(code) {
            bail!("Harbor exchange failure_code must be a lower_snake_case token");
        }
        Ok(Self {
            class,
            stage,
            code: code.to_string(),
            detail_ref,
        })
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ReceiptIdentity {
    pub crucible_run_id: String,
    pub cell_id: String,
    pub cell_run_id: String,
    pub campaign_id: String,
    pub stage_manifest_digest: String,
    pub trial_id: String,
    pub task_id: String,
    pub task_digest: String,
    pub comparison_task_digest: String,
    pub task_set_digest: String,
    pub task_set_size: u64,
    pub retry_policy_digest: String,
    pub agent_kwargs_base_digest: String,
    pub profile_digest: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ReceiptEnvironment {
    pub cell_kind: CellKind,
    pub harness: String,
    pub harness_version: String,
    pub composition: String,
    pub composition_digest: String,
    pub adapter_digest: String,
    pub context_digest: String,
    pub skill_digest: String,
    pub mcp_digest: String,
    pub tool_manifest_digest: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ReceiptEvidence {
    pub request_ref: Option<String>,
    pub result_ref: Option<String>,
    pub evidence_refs: Vec<String>,
    pub transcript_ref: Option<String>,
    pub grader_receipt_ref: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ReceiptGroups {
    pub identity: ReceiptIdentity,
    pub environment: ReceiptEnvironment,
    pub evidence: ReceiptEvidence,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CanonicalTaskReceipt {
    pub schema_version: String,
    pub crucible_run_id: String,
    pub cell_id: String,
    pub cell_run_id: String,
    pub cell_kind: String,
    pub campaign_id: String,
    pub stage_manifest_digest: String,
    pub trial_id: String,
    pub source_cluster: String,
    pub task_id: String,
    pub dockerfile_digest: String,
    pub gateway_digest: String,
    pub gateway_dockerfile_digest: String,
    pub compose_digest: String,
    pub task_digest: String,
    pub comparison_task_digest: String,
    pub task_set_digest: String,
    pub task_set_size: u64,
    pub retry_policy_digest: String,
    pub agent_kwargs_base_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cohort_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_id: Option<String>,
    pub profile_digest: String,
    pub model_requested: Option<String>,
    #[serde(default)]
    pub effort_requested: Option<String>,
    #[serde(default)]
    pub composition_requested: Option<String>,
    #[serde(default)]
    pub agent_kwargs_digest: String,
    #[serde(default)]
    pub agent_allowed_hosts_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_route_resolved: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_effort_resolved: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model_attestation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_effort_attestation: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_identity_verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_resolution_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_source: Option<String>,
    pub harness: String,
    pub harness_version: String,
    pub composition: String,
    pub composition_digest: String,
    pub adapter_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_identity: Option<String>,
    pub context_digest: String,
    pub skill_digest: String,
    pub mcp_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_manifest_digest: Option<String>,
    pub network_mode: String,
    pub transport_network_mode: String,
    pub network_enforcement: String,
    pub task_network_enforcement: String,
    pub trial_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_detail_ref: Option<String>,
    #[serde(default)]
    pub hard_pass: Option<bool>,
    #[serde(default)]
    pub task_points: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_worker_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_worker_cost_usd: Option<f64>,
    #[serde(default)]
    pub grader_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_wall_ms: Option<u64>,
    #[serde(default)]
    pub grader_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_ms: Option<u64>,
    pub transport_retry_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_exchange_request_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_exchange_result_ref: Option<String>,
    #[serde(default)]
    pub evidence_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_ref: Option<String>,
    #[serde(default)]
    pub grader_receipt_ref: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GraderReceipt {
    pub(super) schema_version: String,
    pub(super) campaign_id: String,
    pub(super) trial_id: String,
    pub(super) task_id: String,
    #[serde(default)]
    pub(super) row_id: Option<String>,
    #[serde(default)]
    pub(super) cohort_id: Option<String>,
    #[serde(default)]
    pub(super) baseline_id: Option<String>,
    pub(super) hard_pass: bool,
    pub(super) task_points: f64,
    #[serde(default)]
    pub(super) grader_ms: Option<u64>,
    #[serde(default)]
    pub(super) grader_cost_usd: Option<f64>,
    pub(super) grader_identity: String,
    pub(super) grader_digest: String,
}

impl GraderReceipt {
    pub(super) fn validate(&self) -> Result<()> {
        if self.schema_version != "harness_census.grader_receipt.v1" {
            bail!(
                "unsupported grader receipt schema {:?}",
                self.schema_version
            );
        }
        for (field, value) in [
            ("campaign_id", &self.campaign_id),
            ("trial_id", &self.trial_id),
            ("task_id", &self.task_id),
        ] {
            if value.trim().is_empty() {
                bail!("grader receipt {field} must not be blank");
            }
        }
        for (field, value) in [
            ("row_id", self.row_id.as_deref()),
            ("cohort_id", self.cohort_id.as_deref()),
            ("baseline_id", self.baseline_id.as_deref()),
        ] {
            if let Some(value) = value {
                validate_sha256_digest(&format!("grader receipt {field}"), value)?;
            }
        }
        if !self.task_points.is_finite() || !(0.0..=1.0).contains(&self.task_points) {
            bail!("grader receipt task_points must be finite and between 0 and 1");
        }
        if self
            .grader_cost_usd
            .is_some_and(|cost| !cost.is_finite() || cost < 0.0)
        {
            bail!("grader receipt grader_cost_usd must be finite and non-negative");
        }
        if self.grader_identity != "harness_census_deterministic" {
            bail!("grader receipt grader_identity is not the canonical deterministic grader");
        }
        if !is_hex_len(&self.grader_digest, 64) {
            bail!("grader receipt grader_digest must be bare lowercase SHA-256");
        }
        Ok(())
    }
}
fn validate_sha256_digest(field: &str, value: &str) -> Result<()> {
    let digest = value
        .strip_prefix("sha256:")
        .with_context(|| format!("census receipt {field} must use sha256:<64 lowercase hex>"))?;
    if !is_hex_len(digest, 64) {
        bail!("census receipt {field} must use sha256:<64 lowercase hex>");
    }
    Ok(())
}
fn canonical_array_digest(value: &[Value]) -> Result<String> {
    let bytes = serde_json::to_vec(value).context("serializing census identity array")?;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    Ok(format!("sha256:{:x}", hasher.finalize()))
}

fn validate_controlled_identities(receipt: &CanonicalTaskReceipt) -> Result<()> {
    if receipt.cell_kind != "controlled" {
        return Ok(());
    }
    let model = receipt
        .model_requested
        .as_deref()
        .context("controlled census receipt is missing model_requested")?;
    let effort = receipt
        .effort_requested
        .as_deref()
        .context("controlled census receipt is missing effort_requested")?;
    let route = receipt
        .provider_route_resolved
        .as_deref()
        .context("controlled census receipt is missing provider_route_resolved")?;
    let resolved_effort = receipt
        .provider_effort_resolved
        .as_deref()
        .context("controlled census receipt is missing provider_effort_resolved")?;
    let expected_row = canonical_array_digest(&[
        Value::String(receipt.campaign_id.clone()),
        Value::String(model.to_string()),
        Value::String(effort.to_string()),
        Value::String(receipt.harness.clone()),
        Value::String(receipt.composition.clone()),
    ])?;
    if receipt.row_id.as_deref() != Some(expected_row.as_str()) {
        bail!(
            "controlled census receipt row_id does not match its identity fields: expected {expected_row}, got {:?}",
            receipt.row_id
        );
    }
    let expected_cohort = canonical_array_digest(&[
        Value::String(receipt.campaign_id.clone()),
        Value::String(model.to_string()),
        Value::String(effort.to_string()),
        Value::String(route.to_string()),
        Value::String(resolved_effort.to_string()),
    ])?;
    if receipt.cohort_id.as_deref() != Some(expected_cohort.as_str()) {
        bail!("controlled census receipt cohort_id does not match its identity fields");
    }
    Ok(())
}

pub(super) fn validate_content_ref(field: &str, value: &str) -> Result<()> {
    let (digest, path) = value
        .split_once('@')
        .with_context(|| format!("census receipt {field} must use sha256:<64 hex>@<path>"))?;
    validate_sha256_digest(field, digest)?;
    if path.is_empty()
        || path.starts_with('/')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        || path.chars().any(char::is_control)
    {
        bail!("census receipt {field} has a non-canonical content path");
    }
    Ok(())
}

impl CanonicalTaskReceipt {
    pub(crate) fn success(mut receipt: Self, grader: &GraderReceipt) -> Result<Self> {
        grader.validate()?;
        if !grader.hard_pass {
            bail!("success constructor requires a passing grader result");
        }
        receipt.trial_status = TrialStatus::Success.as_str().to_string();
        receipt.hard_pass = Some(true);
        receipt.task_points = Some(grader.task_points);
        receipt.failure_class = None;
        receipt.failure_stage = None;
        receipt.failure_code = None;
        receipt.validate()?;
        Ok(receipt)
    }

    pub(crate) fn quality_failure(mut receipt: Self, grader: &GraderReceipt) -> Result<Self> {
        grader.validate()?;
        if grader.hard_pass {
            bail!("quality_failure constructor requires a failing grader result");
        }
        receipt.trial_status = TrialStatus::QualityFailure.as_str().to_string();
        receipt.hard_pass = Some(false);
        receipt.task_points = Some(grader.task_points);
        receipt.failure_class = None;
        receipt.failure_stage = None;
        receipt.failure_code = None;
        receipt.validate()?;
        Ok(receipt)
    }

    pub(crate) fn reliability_failure(mut receipt: Self, failure: ReceiptFailure) -> Result<Self> {
        receipt.trial_status = TrialStatus::ReliabilityFailure.as_str().to_string();
        receipt.hard_pass = None;
        receipt.task_points = None;
        receipt.failure_class = Some(failure.class.as_str().to_string());
        receipt.failure_stage = Some(failure.stage.as_str().to_string());
        receipt.failure_code = Some(failure.code);
        receipt.failure_detail_ref = failure.detail_ref;
        receipt.validate()?;
        Ok(receipt)
    }

    pub(crate) fn groups(&self) -> Result<ReceiptGroups> {
        Ok(ReceiptGroups {
            identity: ReceiptIdentity {
                crucible_run_id: self.crucible_run_id.clone(),
                cell_id: self.cell_id.clone(),
                cell_run_id: self.cell_run_id.clone(),
                campaign_id: self.campaign_id.clone(),
                stage_manifest_digest: self.stage_manifest_digest.clone(),
                trial_id: self.trial_id.clone(),
                comparison_task_digest: self.comparison_task_digest.clone(),
                task_id: self.task_id.clone(),
                task_digest: self.task_digest.clone(),
                task_set_digest: self.task_set_digest.clone(),
                task_set_size: self.task_set_size,
                retry_policy_digest: self.retry_policy_digest.clone(),
                agent_kwargs_base_digest: self.agent_kwargs_base_digest.clone(),
                profile_digest: self.profile_digest.clone(),
            },
            environment: ReceiptEnvironment {
                cell_kind: CellKind::parse(&self.cell_kind)?,
                harness: self.harness.clone(),
                harness_version: self.harness_version.clone(),
                composition: self.composition.clone(),
                composition_digest: self.composition_digest.clone(),
                adapter_digest: self.adapter_digest.clone(),
                context_digest: self.context_digest.clone(),
                skill_digest: self.skill_digest.clone(),
                mcp_digest: self.mcp_digest.clone(),
                tool_manifest_digest: self.tool_manifest_digest.clone(),
            },
            evidence: ReceiptEvidence {
                request_ref: self.runner_exchange_request_ref.clone(),
                result_ref: self.runner_exchange_result_ref.clone(),
                evidence_refs: self.evidence_refs.clone(),
                transcript_ref: self.transcript_ref.clone(),
                grader_receipt_ref: self.grader_receipt_ref.clone(),
            },
        })
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.schema_version != CENSUS_TRIAL_RECEIPT_SCHEMA {
            bail!(
                "unsupported census receipt schema {:?}",
                self.schema_version
            );
        }
        let ReceiptGroups {
            identity,
            environment,
            evidence,
        } = self.groups()?;
        let _group_values = (
            &identity.crucible_run_id,
            &identity.cell_id,
            &identity.cell_run_id,
            &identity.campaign_id,
            &identity.stage_manifest_digest,
            &identity.trial_id,
            &identity.task_id,
            &identity.task_digest,
            &identity.comparison_task_digest,
            &identity.task_set_digest,
            identity.task_set_size,
            &identity.retry_policy_digest,
            &identity.agent_kwargs_base_digest,
            &identity.profile_digest,
            &environment.cell_kind,
            &environment.harness,
            &environment.harness_version,
            &environment.composition,
            &environment.composition_digest,
            &environment.adapter_digest,
            &environment.context_digest,
            &environment.skill_digest,
            &environment.mcp_digest,
            &environment.tool_manifest_digest,
            &evidence.request_ref,
            &evidence.result_ref,
            &evidence.evidence_refs,
            &evidence.transcript_ref,
            &evidence.grader_receipt_ref,
        );
        for (name, value) in [
            ("crucible_run_id", &self.crucible_run_id),
            ("cell_id", &self.cell_id),
            ("cell_run_id", &self.cell_run_id),
            ("campaign_id", &self.campaign_id),
            ("stage_manifest_digest", &self.stage_manifest_digest),
            ("trial_id", &self.trial_id),
            ("task_id", &self.task_id),
            ("task_digest", &self.task_digest),
            ("dockerfile_digest", &self.dockerfile_digest),
            ("gateway_digest", &self.gateway_digest),
            ("gateway_dockerfile_digest", &self.gateway_dockerfile_digest),
            ("compose_digest", &self.compose_digest),
            ("comparison_task_digest", &self.comparison_task_digest),
            ("task_set_digest", &self.task_set_digest),
            ("retry_policy_digest", &self.retry_policy_digest),
            ("agent_kwargs_base_digest", &self.agent_kwargs_base_digest),
            ("profile_digest", &self.profile_digest),
            ("agent_kwargs_digest", &self.agent_kwargs_digest),
            (
                "agent_allowed_hosts_digest",
                &self.agent_allowed_hosts_digest,
            ),
            ("harness", &self.harness),
            ("harness_version", &self.harness_version),
            ("composition", &self.composition),
            ("composition_digest", &self.composition_digest),
            ("adapter_digest", &self.adapter_digest),
            ("context_digest", &self.context_digest),
            ("skill_digest", &self.skill_digest),
            ("mcp_digest", &self.mcp_digest),
            ("network_mode", &self.network_mode),
            ("transport_network_mode", &self.transport_network_mode),
            ("network_enforcement", &self.network_enforcement),
            ("task_network_enforcement", &self.task_network_enforcement),
        ] {
            if value.trim().is_empty() {
                bail!("census receipt field {name} must not be blank");
            }
        }
        for (name, value) in [
            ("stage_manifest_digest", &self.stage_manifest_digest),
            ("task_digest", &self.task_digest),
            ("dockerfile_digest", &self.dockerfile_digest),
            ("gateway_digest", &self.gateway_digest),
            ("gateway_dockerfile_digest", &self.gateway_dockerfile_digest),
            ("compose_digest", &self.compose_digest),
            ("task_set_digest", &self.task_set_digest),
            ("retry_policy_digest", &self.retry_policy_digest),
            ("comparison_task_digest", &self.comparison_task_digest),
            ("profile_digest", &self.profile_digest),
            ("agent_kwargs_digest", &self.agent_kwargs_digest),
            (
                "agent_allowed_hosts_digest",
                &self.agent_allowed_hosts_digest,
            ),
            ("composition_digest", &self.composition_digest),
            ("adapter_digest", &self.adapter_digest),
            ("context_digest", &self.context_digest),
            ("skill_digest", &self.skill_digest),
            ("mcp_digest", &self.mcp_digest),
        ] {
            validate_sha256_digest(name, value)?;
        }
        let _cell_kind = CellKind::parse(&self.cell_kind)?;
        if self.task_set_size == 0 {
            bail!("census receipt task_set_size must be greater than zero");
        }
        if self.campaign_id == "harness-census-v0" && self.task_set_size != 3 {
            bail!("harness-census-v0 receipts require task_set_size=3");
        }
        validate_controlled_identities(self)?;
        if self.cell_run_id != format!("{}--{}", self.campaign_id, self.cell_id) {
            bail!("census receipt cell_run_id must equal campaign_id--cell_id");
        }
        let trial_status = TrialStatus::parse(&self.trial_status)?;
        for (name, value) in [
            (
                "runner_exchange_request_ref",
                self.runner_exchange_request_ref.as_deref(),
            ),
            (
                "runner_exchange_result_ref",
                self.runner_exchange_result_ref.as_deref(),
            ),
            ("failure_detail_ref", self.failure_detail_ref.as_deref()),
            ("transcript_ref", self.transcript_ref.as_deref()),
            ("grader_receipt_ref", self.grader_receipt_ref.as_deref()),
        ] {
            if let Some(value) = value {
                validate_content_ref(name, value)?;
            }
        }
        for (name, value) in [
            ("row_id", self.row_id.as_deref()),
            ("cohort_id", self.cohort_id.as_deref()),
            ("baseline_id", self.baseline_id.as_deref()),
        ] {
            if let Some(value) = value {
                validate_sha256_digest(name, value)?;
            }
        }
        for value in &self.evidence_refs {
            validate_content_ref("evidence_refs", value)?;
        }
        if trial_status == TrialStatus::ReliabilityFailure {
            ReceiptFailure::parse(
                self.failure_class.as_deref(),
                self.failure_stage.as_deref(),
                self.failure_code.as_deref(),
                self.failure_detail_ref.clone(),
            )?;
        }
        let expected_composition = match self.cell_kind.as_str() {
            "controlled" => {
                ["controlled_raw", "controlled_enriched"].contains(&self.composition.as_str())
            }
            "native_default" => self.composition == "native_default",
            _ => false,
        };
        if !expected_composition {
            bail!("census cell_kind and composition are contradictory");
        }
        let expected_network = (
            "public",
            "allowlist",
            "docker_internal_mint_gateway",
            "docker_internal_network",
        );
        if (
            self.network_mode.as_str(),
            self.transport_network_mode.as_str(),
            self.network_enforcement.as_str(),
            self.task_network_enforcement.as_str(),
        ) != expected_network
        {
            bail!("census network authority does not match cell kind");
        }
        if !matches!(self.cell_kind.as_str(), "controlled" | "native_default") {
            bail!("unsupported census cell_kind {:?}", self.cell_kind);
        }
        if !matches!(
            self.trial_status.as_str(),
            "success" | "quality_failure" | "reliability_failure"
        ) {
            bail!("unsupported census trial_status {:?}", self.trial_status);
        }
        if self.trial_status != "reliability_failure" {
            if self.cell_kind == "controlled" {
                let requested_model = self
                    .model_requested
                    .as_deref()
                    .context("controlled receipt missing requested model")?;
                let resolved_model = self
                    .provider_route_resolved
                    .as_deref()
                    .context("controlled receipt missing resolved model")?;
                let observed_model = self
                    .response_model_attestation
                    .as_deref()
                    .context("controlled receipt missing observed model")?;
                if requested_model != resolved_model || resolved_model != observed_model {
                    bail!(
                        "controlled requested/resolved/observed model identity must match exactly"
                    );
                }
                let requested_effort = self
                    .effort_requested
                    .as_deref()
                    .context("controlled receipt missing requested effort")?;
                let resolved_effort = self
                    .provider_effort_resolved
                    .as_deref()
                    .context("controlled receipt missing resolved effort")?;
                let observed_effort = self
                    .response_effort_attestation
                    .as_deref()
                    .context("controlled receipt missing observed effort")?;
                if requested_effort != resolved_effort || resolved_effort != observed_effort {
                    bail!("controlled requested/resolved/observed effort must match exactly");
                }
                if self.response_identity_verified != Some(true) {
                    bail!("controlled receipt requires verified response identity");
                }
            } else {
                let observed_model = self
                    .response_model_attestation
                    .as_deref()
                    .context("native receipt requires observed model evidence")?;
                if self.provider_route_resolved.as_deref() != Some(observed_model) {
                    bail!("native resolved model must equal observed adapter identity");
                }
                if self.effort_source.is_none() {
                    bail!("native receipt requires explicit effort source evidence");
                }
                if self.response_effort_attestation.is_some()
                    && self.response_effort_attestation != self.provider_effort_resolved
                {
                    bail!("native effort evidence disagrees with resolved adapter effort");
                }
            }
        }
        match self.cell_kind.as_str() {
            "controlled" => {
                if self.row_id.is_none() || self.cohort_id.is_none() || self.baseline_id.is_some() {
                    bail!("controlled census receipts require row_id/cohort_id and forbid baseline_id");
                }
            }
            "native_default" => {
                if self.baseline_id.is_none() || self.row_id.is_some() || self.cohort_id.is_some() {
                    bail!(
                        "native-default receipts require baseline_id and forbid row_id/cohort_id"
                    );
                }
            }
            _ => bail!("unsupported census cell_kind {:?}", self.cell_kind),
        }
        if self.trial_status != "reliability_failure"
            && self.cell_kind == "controlled"
            && (self.row_id.is_none()
                || self.cohort_id.is_none()
                || self.model_requested.is_none()
                || self.effort_requested.is_none()
                || self.provider_route_resolved.is_none()
                || self.provider_effort_resolved.is_none())
        {
            bail!(
                "controlled census receipts require row/cohort and resolved model-effort identity"
            );
        }
        if self.trial_status != "reliability_failure"
            && self.cell_kind == "native_default"
            && (self.baseline_id.is_none()
                || self.default_resolution_source.is_none()
                || self.provider_route_resolved.is_none()
                || self.provider_effort_resolved.is_none()
                || self.system_identity.is_none())
        {
            bail!("native-default receipts require baseline and resolved default identity");
        }
        if self
            .task_points
            .is_some_and(|points| !points.is_finite() || !(0.0..=1.0).contains(&points))
        {
            bail!("census receipt task_points must be finite and between 0 and 1");
        }
        match self.trial_status.as_str() {
            "success" if self.hard_pass != Some(true) || self.task_points.is_none() => {
                bail!("success requires hard_pass=true and task_points")
            }
            "quality_failure" if self.hard_pass != Some(false) || self.task_points.is_none() => {
                bail!("quality_failure requires hard_pass=false and task_points")
            }
            "reliability_failure" if self.hard_pass.is_some() || self.task_points.is_some() => {
                bail!("reliability_failure cannot carry quality score fields")
            }
            _ => {}
        }
        if self.trial_status == "reliability_failure"
            && (self.failure_class.is_none()
                || self.failure_stage.is_none()
                || self.failure_code.is_none())
        {
            bail!("reliability_failure requires class, stage, and code");
        }
        if self.trial_status != "reliability_failure"
            && (self.failure_class.is_some()
                || self.failure_stage.is_some()
                || self.failure_code.is_some())
        {
            bail!("quality outcomes cannot carry reliability failure fields");
        }
        if self.response_identity_verified == Some(false)
            && self.trial_status != "reliability_failure"
        {
            bail!("quality outcomes require verified response identity");
        }
        Ok(())
    }
}
