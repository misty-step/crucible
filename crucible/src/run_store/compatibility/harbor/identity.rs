use super::*;
/// Build the stable legacy config identity for one canonical Harbor receipt.
/// Every execution axis remains explicit so unrelated trials never share history.
pub(in crate::run_store) fn harbor_receipt_config_id(receipt: &CanonicalTaskReceipt) -> String {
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
pub(super) struct ProjectedHarborRefs {
    pub(super) request_ref: String,
    pub(super) result_ref: String,
    pub(super) failure_detail_ref: Option<String>,
    pub(super) grader_receipt_ref: Option<String>,
    pub(super) transcript_ref: Option<String>,
    pub(super) evidence_refs: Vec<String>,
}

pub(super) fn projected_harbor_refs(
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

pub(super) fn same_ref_identity(field: &str, left: &str, right: &str) -> Result<bool> {
    Ok(normalized_ref_digest(field, left)? == normalized_ref_digest(field, right)?)
}

pub(super) fn normalize_receipt_identity(value: &Value) -> Result<Value> {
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
    pub(super) report_path: PathBuf,
    pub(super) stage_manifest_digest: String,
}

/// Typed Harbor inputs for the legacy projection of one canonical attempt.
pub(crate) struct HarborTrialProjection<'a> {
    pub(super) request: &'a RunnerExchangeRequest,
    pub(super) result: &'a RunnerExchangeResult,
    pub(super) receipt: &'a CanonicalTaskReceipt,
    pub(super) trial: &'a Value,
    pub(super) prevalidated: Option<&'a PreparedHarborTrial>,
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
