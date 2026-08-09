use super::*;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize)]
pub struct PersistedHarborTrial {
    pub schema_version: &'static str,
    pub db: String,
    pub run_id: String,
    pub crucible_run_id: String,
    pub cell_id: String,
    pub cell_run_id: String,
    pub task_set_digest: String,
    pub task_set_size: u64,
    pub retry_policy_digest: String,
    pub comparison_task_digest: String,
    pub agent_kwargs_base_digest: String,
    pub trial_id: String,
    pub receipt_id: String,
    pub exchange_record_id: i64,
    pub trial_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_detail_ref: Option<String>,
    pub request_ref: String,
    pub result_ref: String,
    pub stage_manifest_digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grader_receipt_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript_ref: Option<String>,
    pub evidence_refs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cohort_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_id: Option<String>,
    pub profile_digest: String,
}
/// Durable comparison of one controlled harness census campaign.
///
/// This is deliberately descriptive: it carries per-cell Wilson intervals and
/// task identities, but it does not invent a significance test for six arms.
pub const CENSUS_COMPARISON_SCHEMA: &str = "harness_census.comparison.v1";

#[derive(Debug, Clone, Serialize)]
pub struct CensusComparison {
    pub schema_version: &'static str,
    pub comparison_id: String,
    pub db: String,
    pub comparison_kind: &'static str,
    pub attribution: &'static str,
    pub scope: &'static str,
    pub strictness: &'static str,
    pub shared_task_count: usize,
    pub interval: &'static str,
    pub resolution: &'static str,
    pub noise_floor_verdict: &'static str,
    pub target_delta: f64,
    pub campaign_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cohort_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_requested: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_requested: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_route_resolved: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_effort_resolved: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_set_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_set_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_manifest_digest: Option<String>,
    pub cell_run_ids: Vec<String>,
    pub harness_comparisons: Vec<CensusHarnessComparison>,
    pub expected_cell_count: usize,
    pub present_cell_count: usize,
    pub eligible_cell_count: usize,
    pub execution_complete: bool,
    pub eligible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<String>,
    pub note: String,
    pub cells: Vec<CensusCell>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CensusCell {
    pub cell_id: String,
    pub cell_run_id: String,
    pub cell_kind: String,
    pub harness: String,
    pub harness_version: String,
    pub composition: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cohort_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_requested: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_requested: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_route_resolved: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_effort_resolved: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_resolution_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model_attestation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_effort_attestation: Option<String>,
    pub adapter_digest: String,
    pub agent_kwargs_digest: String,
    pub composition_digest: String,
    pub agent_allowed_hosts_digest: String,
    pub stage_manifest_digest: String,
    pub task_set_digest: String,
    pub task_set_size: u64,
    pub retry_policy_digest: String,
    pub agent_kwargs_base_digest: String,
    pub profile_digest: String,
    pub context_digest: String,
    pub skill_digest: String,
    pub mcp_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_manifest_digest: Option<String>,
    pub network_mode: String,
    pub transport_network_mode: String,
    pub network_enforcement: String,
    pub task_network_enforcement: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dockerfile_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_dockerfile_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compose_digest: Option<String>,
    pub task_scores: Vec<CensusTaskScore>,
    pub successes: u64,
    pub n: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lower: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upper: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    pub execution_complete: bool,
    pub eligible: bool,
    pub eligibility_reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CensusTaskScore {
    pub task_id: String,
    pub trial_id: String,
    pub campaign_id: String,
    pub task_digest: String,
    pub comparison_task_digest: String,
    pub trial_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hard_pass: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_points: Option<f64>,
}
#[derive(Debug, Clone, Serialize)]
pub struct CensusHarnessComparison {
    pub harness: String,
    pub raw_cell_run_id: String,
    pub enriched_cell_run_id: String,
    pub shared_task_count: usize,
    pub task_deltas: Vec<CensusTaskPointDelta>,
    pub point_delta: f64,
    pub meets_target: bool,
    pub interval: CensusDeltaInterval,
    pub noise_floor_verdict: &'static str,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winner: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CensusTaskPointDelta {
    pub task_id: String,
    pub raw_points: f64,
    pub enriched_points: f64,
    pub delta: f64,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct CensusDeltaInterval {
    pub point: f64,
    pub lower: f64,
    pub upper: f64,
    pub confidence: f64,
    pub method: &'static str,
    pub interpretation: &'static str,
    pub ensemble: usize,
    pub resamples: usize,
    pub seed: u64,
}
#[derive(Debug, Default)]
pub(super) struct CensusCellInput {
    pub(super) receipts: Vec<Value>,
    pub(super) trusted: Option<bool>,
    pub(super) cell_status: Option<String>,
    pub(super) successes: Option<u64>,
    pub(super) n: Option<u64>,
    pub(super) point: Option<f64>,
    pub(super) lower: Option<f64>,
    pub(super) upper: Option<f64>,
    pub(super) confidence: Option<f64>,
    pub(super) method: Option<String>,
}

/// Build and persist the frozen six-cell controlled census comparison.
///
/// This query intentionally does not reuse pairwise comparison attribution:
/// three harnesses and two compositions are a whole-product view, so a valid
/// result is always `config_delta` with `scope: cross_harness`.
pub fn compare_census(db_path: &Path, campaign_id: &str) -> Result<CensusComparison> {
    let conn = open_initialized(db_path)?;
    let mut statement = conn.prepare(
        "SELECT c.receipt_json, c.cell_run_id, r.trusted, r.cell_status,
                r.successes, r.n, r.point, r.lower, r.upper, r.confidence,
                r.score_method
         FROM harness_census_receipts c
         LEFT JOIN run_records r ON r.run_id = c.cell_run_id
         WHERE c.campaign_id = ?1
         ORDER BY c.cell_run_id, c.task_id, c.crucible_run_id",
    )?;
    let mut grouped = BTreeMap::<String, CensusCellInput>::new();
    for row in statement.query_map(params![campaign_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<i64>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<i64>>(4)?,
            row.get::<_, Option<i64>>(5)?,
            row.get::<_, Option<f64>>(6)?,
            row.get::<_, Option<f64>>(7)?,
            row.get::<_, Option<f64>>(8)?,
            row.get::<_, Option<f64>>(9)?,
            row.get::<_, Option<String>>(10)?,
        ))
    })? {
        let (
            receipt_json,
            cell_run_id,
            trusted,
            cell_status,
            successes,
            n,
            point,
            lower,
            upper,
            confidence,
            method,
        ) = row?;
        let receipt: Value = serde_json::from_str(&receipt_json)
            .with_context(|| "parsing persisted census receipt for comparison")?;
        let key = receipt
            .get("cell_run_id")
            .and_then(Value::as_str)
            .or(cell_run_id.as_deref())
            .unwrap_or_default()
            .to_string();
        if key.is_empty() {
            continue;
        }
        let cell = grouped.entry(key).or_default();
        cell.receipts.push(receipt);
        if cell.trusted.is_none() {
            cell.trusted = trusted.map(|value| value != 0);
            cell.cell_status = cell_status;
            cell.successes = successes.map(i64_to_u64);
            cell.n = n.map(i64_to_u64);
            cell.point = point;
            cell.lower = lower;
            cell.upper = upper;
            cell.confidence = confidence;
            cell.method = method;
        }
    }

    let mut cells = grouped
        .into_iter()
        .map(|(key, input)| census_cell_from_input(key, input))
        .collect::<Vec<_>>();
    // Native-default baseline receipts can share a campaign with the
    // controlled cohort. Compare the controlled cohort when one is present;
    // never let a native cell inflate or satisfy the six-cell claim.
    if cells.iter().any(|cell| cell.cell_kind == "controlled") {
        cells.retain(|cell| cell.cell_kind == "controlled");
    }
    cells.sort_by(|left, right| {
        left.harness
            .cmp(&right.harness)
            .then_with(|| left.composition.cmp(&right.composition))
            .then_with(|| left.cell_run_id.cmp(&right.cell_run_id))
    });

    let campaign_matches = cells.iter().all(|cell| {
        cell.task_scores
            .iter()
            .all(|score| score.campaign_id == campaign_id)
    });
    let six_cells = cells.len() == 6;
    let harnesses = cells
        .iter()
        .map(|cell| cell.harness.as_str())
        .collect::<BTreeSet<_>>();
    let compositions = cells
        .iter()
        .map(|cell| cell.composition.as_str())
        .collect::<BTreeSet<_>>();
    let pairs = cells
        .iter()
        .map(|cell| (cell.harness.as_str(), cell.composition.as_str()))
        .collect::<BTreeSet<_>>();
    let expected_compositions = BTreeSet::from(["controlled_enriched", "controlled_raw"]);
    let unique_row_ids = cells
        .iter()
        .filter_map(|cell| cell.row_id.as_deref())
        .collect::<BTreeSet<_>>();
    let identity_match = cells.first().is_some_and(|first| {
        let base = census_cell_identity(first);
        cells.iter().all(|cell| census_cell_identity(cell) == base)
    });
    let task_identity_match = cells.first().is_some_and(|first| {
        let base = census_task_identity(first);
        cells.iter().all(|cell| census_task_identity(cell) == base)
    });
    let row_cohort_identity_match = cells.iter().all(census_row_cohort_identity_match);
    let pair_identity_match = census_pair_identity_match(&cells);
    let complete = six_cells && cells.iter().all(|cell| cell.execution_complete);
    let eligible = complete
        && campaign_matches
        && harnesses.len() == 3
        && compositions == expected_compositions
        && pairs.len() == 6
        && unique_row_ids.len() == 6
        && identity_match
        && task_identity_match
        && pair_identity_match
        && row_cohort_identity_match
        && cells.iter().all(|cell| cell.eligible);
    let scope = if eligible {
        "cross_harness"
    } else {
        "product_local"
    };
    let cohort_id = unique_cell_field(&cells, |cell| cell.cohort_id.as_deref());
    let model_requested = unique_cell_field(&cells, |cell| cell.model_requested.as_deref());
    let effort_requested = unique_cell_field(&cells, |cell| cell.effort_requested.as_deref());
    let provider_route_resolved =
        unique_cell_field(&cells, |cell| cell.provider_route_resolved.as_deref());
    let provider_effort_resolved =
        unique_cell_field(&cells, |cell| cell.provider_effort_resolved.as_deref());
    let task_set_digest = unique_cell_field(&cells, |cell| Some(cell.task_set_digest.as_str()));
    let task_set_size = unique_u64_field(&cells, |cell| Some(cell.task_set_size));
    let shared_task_count = if task_identity_match {
        cells.first().map_or(0, |cell| cell.task_scores.len())
    } else {
        0
    };
    let harness_comparisons = census_harness_comparisons(&cells, eligible);
    let target_delta = 1.0;
    let comparison_id = census_comparison_id(campaign_id, &cells)?;
    let note = if eligible {
        "Eligible six-cell controlled cohort; raw-vs-enriched task deltas are exact descriptive points with deterministic intervals, but n=3 is underpowered and no winner claim is made.".to_string()
    } else {
        "Product-local census view only: the exact six-cell controlled cohort is incomplete or identity-mismatched; no six-arm claim is made.".to_string()
    };
    let comparison = CensusComparison {
        stage_manifest_digest: unique_cell_field(&cells, |cell| {
            Some(cell.stage_manifest_digest.as_str())
        }),
        cell_run_ids: cells.iter().map(|cell| cell.cell_run_id.clone()).collect(),
        schema_version: CENSUS_COMPARISON_SCHEMA,
        comparison_id,
        db: db_path.display().to_string(),
        comparison_kind: "census_comparison",
        attribution: "config_delta",
        scope,
        strictness: "exact_six_cell_controlled",
        interval: "wilson_per_cell+bootstrap_envelope_descriptive",
        shared_task_count,
        resolution: if eligible {
            "underpowered"
        } else {
            "not_computed"
        },
        noise_floor_verdict: if eligible {
            "underpowered"
        } else {
            "not_computed"
        },
        target_delta,
        campaign_id: campaign_id.to_string(),
        cohort_id,
        model_requested,
        effort_requested,
        provider_route_resolved,
        provider_effort_resolved,
        task_set_digest,
        task_set_size,
        expected_cell_count: 6,
        harness_comparisons,
        present_cell_count: cells.len(),
        eligible_cell_count: cells.iter().filter(|cell| cell.eligible).count(),
        execution_complete: complete,
        eligible,
        claim: eligible.then(|| "six_cell_cross_harness".to_string()),
        note,
        cells,
    };
    let comparison_json =
        serde_json::to_string(&comparison).context("serializing census comparison")?;
    conn.execute(
        "INSERT OR REPLACE INTO harness_census_comparisons
         (comparison_id, campaign_id, cohort_id, task_set_digest, attribution, scope,
          comparison_json, created_at_unix_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            &comparison.comparison_id,
            &comparison.campaign_id,
            comparison.cohort_id.as_deref(),
            comparison.task_set_digest.as_deref(),
            comparison.attribution,
            comparison.scope,
            comparison_json,
            now_unix_ms()?,
        ],
    )?;
    Ok(comparison)
}

pub(super) fn census_cell_from_input(cell_run_id: String, input: CensusCellInput) -> CensusCell {
    let first = input.receipts.first();
    let string = |field: &str| {
        first
            .and_then(|value| value.get(field))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let optional_string = |field: &str| {
        first
            .and_then(|value| value.get(field))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let mut task_scores = input
        .receipts
        .iter()
        .map(|receipt| CensusTaskScore {
            task_id: optional_string_value(receipt, "task_id"),
            trial_id: optional_string_value(receipt, "trial_id"),
            campaign_id: optional_string_value(receipt, "campaign_id"),
            task_digest: optional_string_value(receipt, "task_digest"),
            comparison_task_digest: optional_string_value(receipt, "comparison_task_digest"),
            trial_status: optional_string_value(receipt, "trial_status"),
            hard_pass: receipt.get("hard_pass").and_then(Value::as_bool),
            task_points: receipt.get("task_points").and_then(Value::as_f64),
        })
        .collect::<Vec<_>>();
    task_scores.sort_by(|left, right| {
        left.task_id
            .cmp(&right.task_id)
            .then_with(|| left.trial_id.cmp(&right.trial_id))
    });
    let execution_complete = input.cell_status.as_deref() == Some("complete");
    let mut reasons = Vec::new();
    if input.trusted != Some(true) {
        reasons.push("untrusted".to_string());
    }
    if !execution_complete {
        reasons.push("execution_incomplete".to_string());
    }
    if string("cell_kind") != "controlled" {
        reasons.push("cell_not_controlled".to_string());
    }
    if task_scores.len() != 3 {
        reasons.push("requires_three_task_receipts".to_string());
    }
    let mut task_ids = BTreeSet::new();
    for score in &task_scores {
        if !task_ids.insert(score.task_id.as_str()) {
            reasons.push("duplicate_task_id".to_string());
        }
        let terminal_quality = match score.trial_status.as_str() {
            "success" => score.hard_pass == Some(true),
            "quality_failure" => score.hard_pass == Some(false),
            _ => false,
        };
        if !terminal_quality {
            reasons.push(format!(
                "task_{}_not_terminal_quality_outcome",
                score.task_id
            ));
        }
        if score
            .task_points
            .is_none_or(|value| !value.is_finite() || !(0.0..=1.0).contains(&value))
        {
            reasons.push(format!("task_{}_points_out_of_bounds", score.task_id));
        }
        for (field, value) in [
            ("task_id", score.task_id.as_str()),
            ("trial_id", score.trial_id.as_str()),
            ("campaign_id", score.campaign_id.as_str()),
            ("task_digest", score.task_digest.as_str()),
            (
                "comparison_task_digest",
                score.comparison_task_digest.as_str(),
            ),
            ("trial_status", score.trial_status.as_str()),
        ] {
            if value.is_empty() {
                reasons.push(format!("missing_task_{field}"));
            }
        }
    }
    if let Some(first) = first {
        for field in [
            "campaign_id",
            "cell_id",
            "cell_run_id",
            "cell_kind",
            "cohort_id",
            "baseline_id",
            "model_requested",
            "effort_requested",
            "provider_route_resolved",
            "provider_effort_resolved",
            "default_resolution_source",
            "effort_source",
            "response_model_attestation",
            "response_effort_attestation",
            "adapter_digest",
            "agent_kwargs_digest",
            "composition_digest",
            "agent_allowed_hosts_digest",
            "stage_manifest_digest",
            "task_set_digest",
            "task_set_size",
            "retry_policy_digest",
            "agent_kwargs_base_digest",
            "profile_digest",
            "context_digest",
            "skill_digest",
            "mcp_digest",
            "tool_manifest_digest",
            "network_mode",
            "transport_network_mode",
            "network_enforcement",
            "task_network_enforcement",
            "dockerfile_digest",
            "gateway_digest",
            "gateway_dockerfile_digest",
            "compose_digest",
        ] {
            if input
                .receipts
                .iter()
                .skip(1)
                .any(|receipt| receipt.get(field) != first.get(field))
            {
                reasons.push(format!("receipt_identity_mismatch_{field}"));
            }
        }
    }
    for (field, value) in [
        ("cell_id", string("cell_id")),
        ("harness", string("harness")),
        ("harness_version", string("harness_version")),
        ("composition", string("composition")),
        ("stage_manifest_digest", string("stage_manifest_digest")),
        ("task_set_digest", string("task_set_digest")),
        ("retry_policy_digest", string("retry_policy_digest")),
        (
            "agent_kwargs_base_digest",
            string("agent_kwargs_base_digest"),
        ),
        ("profile_digest", string("profile_digest")),
        ("context_digest", string("context_digest")),
        ("skill_digest", string("skill_digest")),
        ("mcp_digest", string("mcp_digest")),
        ("network_mode", string("network_mode")),
        ("transport_network_mode", string("transport_network_mode")),
        ("network_enforcement", string("network_enforcement")),
        (
            "task_network_enforcement",
            string("task_network_enforcement"),
        ),
        ("adapter_digest", string("adapter_digest")),
        ("agent_kwargs_digest", string("agent_kwargs_digest")),
        ("composition_digest", string("composition_digest")),
        (
            "agent_allowed_hosts_digest",
            string("agent_allowed_hosts_digest"),
        ),
        ("dockerfile_digest", string("dockerfile_digest")),
        ("gateway_digest", string("gateway_digest")),
        (
            "gateway_dockerfile_digest",
            string("gateway_dockerfile_digest"),
        ),
        ("compose_digest", string("compose_digest")),
    ] {
        if value.is_empty() {
            reasons.push(format!("missing_{field}"));
        }
    }
    for (field, expected) in [
        ("network_mode", "public"),
        ("transport_network_mode", "allowlist"),
        ("network_enforcement", "docker_internal_mint_gateway"),
        ("task_network_enforcement", "docker_internal_network"),
    ] {
        if string(field) != expected {
            reasons.push(format!("noncanonical_{field}"));
        }
    }
    if optional_string("cohort_id").is_none() {
        reasons.push("missing_cohort_id".to_string());
    }
    if optional_string("model_requested").is_none() {
        reasons.push("missing_model_requested".to_string());
    }
    if optional_string("effort_requested").is_none() {
        reasons.push("missing_effort_requested".to_string());
    }
    if optional_string("provider_route_resolved").is_none() {
        reasons.push("missing_provider_route_resolved".to_string());
    }
    if optional_string("provider_effort_resolved").is_none() {
        reasons.push("missing_provider_effort_resolved".to_string());
    }
    if first
        .and_then(|value| value.get("task_set_size"))
        .and_then(Value::as_u64)
        != Some(3)
    {
        reasons.push("task_set_size_must_be_three".to_string());
    }
    reasons.sort();
    reasons.dedup();
    CensusCell {
        cell_id: string("cell_id"),
        cell_run_id,
        cell_kind: string("cell_kind"),
        harness: string("harness"),
        harness_version: string("harness_version"),
        composition: string("composition"),
        row_id: optional_string("row_id"),
        cohort_id: optional_string("cohort_id"),
        baseline_id: optional_string("baseline_id"),
        model_requested: optional_string("model_requested"),
        effort_requested: optional_string("effort_requested"),
        provider_route_resolved: optional_string("provider_route_resolved"),
        provider_effort_resolved: optional_string("provider_effort_resolved"),
        default_resolution_source: optional_string("default_resolution_source"),
        effort_source: optional_string("effort_source"),
        response_model_attestation: optional_string("response_model_attestation"),
        response_effort_attestation: optional_string("response_effort_attestation"),
        adapter_digest: string("adapter_digest"),
        agent_kwargs_digest: string("agent_kwargs_digest"),
        composition_digest: string("composition_digest"),
        agent_allowed_hosts_digest: string("agent_allowed_hosts_digest"),
        stage_manifest_digest: string("stage_manifest_digest"),
        task_set_digest: string("task_set_digest"),
        task_set_size: first
            .and_then(|value| value.get("task_set_size"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        retry_policy_digest: string("retry_policy_digest"),
        agent_kwargs_base_digest: string("agent_kwargs_base_digest"),
        profile_digest: string("profile_digest"),
        context_digest: string("context_digest"),
        skill_digest: string("skill_digest"),
        mcp_digest: string("mcp_digest"),
        tool_manifest_digest: optional_string("tool_manifest_digest"),
        network_mode: string("network_mode"),
        transport_network_mode: string("transport_network_mode"),
        network_enforcement: string("network_enforcement"),
        task_network_enforcement: string("task_network_enforcement"),
        dockerfile_digest: optional_string("dockerfile_digest"),
        gateway_digest: optional_string("gateway_digest"),
        gateway_dockerfile_digest: optional_string("gateway_dockerfile_digest"),
        compose_digest: optional_string("compose_digest"),
        task_scores,
        successes: input.successes.unwrap_or(0),
        n: input.n.unwrap_or(0),
        point: input.point,
        lower: input.lower,
        upper: input.upper,
        confidence: input.confidence,
        method: input.method,
        execution_complete,
        eligible: reasons.is_empty(),
        eligibility_reasons: reasons,
    }
}

fn optional_string_value(value: &Value, field: &str) -> String {
    value
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn census_cell_identity(cell: &CensusCell) -> Vec<String> {
    [
        cell.cell_kind.clone(),
        cell.cohort_id.clone().unwrap_or_default(),
        cell.model_requested.clone().unwrap_or_default(),
        cell.effort_requested.clone().unwrap_or_default(),
        cell.provider_route_resolved.clone().unwrap_or_default(),
        cell.provider_effort_resolved.clone().unwrap_or_default(),
        cell.response_model_attestation.clone().unwrap_or_default(),
        cell.response_effort_attestation.clone().unwrap_or_default(),
        cell.agent_allowed_hosts_digest.clone(),
        cell.stage_manifest_digest.clone(),
        cell.task_set_digest.clone(),
        cell.task_set_size.to_string(),
        cell.retry_policy_digest.clone(),
        cell.agent_kwargs_base_digest.clone(),
        cell.network_mode.clone(),
        cell.transport_network_mode.clone(),
        cell.network_enforcement.clone(),
        cell.task_network_enforcement.clone(),
        cell.gateway_digest.clone().unwrap_or_default(),
        cell.gateway_dockerfile_digest.clone().unwrap_or_default(),
        cell.compose_digest.clone().unwrap_or_default(),
    ]
    .into_iter()
    .collect()
}

pub(super) fn census_pair_identity_match(cells: &[CensusCell]) -> bool {
    let mut by_harness = BTreeMap::<&str, Vec<&CensusCell>>::new();
    for cell in cells {
        by_harness
            .entry(cell.harness.as_str())
            .or_default()
            .push(cell);
    }
    by_harness.len() == 3
        && by_harness.values().all(|pair| {
            pair.len() == 2
                && pair[0].harness_version == pair[1].harness_version
                && pair[0].adapter_digest == pair[1].adapter_digest
                && pair[0].profile_digest == pair[1].profile_digest
                && pair[0].dockerfile_digest == pair[1].dockerfile_digest
        })
}

pub(super) fn census_row_cohort_identity_match(cell: &CensusCell) -> bool {
    let Some(task) = cell.task_scores.first() else {
        return false;
    };
    let Some(row_id) = cell.row_id.as_deref() else {
        return false;
    };
    let Some(cohort_id) = cell.cohort_id.as_deref() else {
        return false;
    };
    let row = census_identity_digest(&[
        task.campaign_id.clone(),
        cell.model_requested.clone().unwrap_or_default(),
        cell.effort_requested.clone().unwrap_or_default(),
        cell.harness.clone(),
        cell.composition.clone(),
    ]);
    let cohort = census_identity_digest(&[
        task.campaign_id.clone(),
        cell.model_requested.clone().unwrap_or_default(),
        cell.effort_requested.clone().unwrap_or_default(),
        cell.provider_route_resolved.clone().unwrap_or_default(),
        cell.provider_effort_resolved.clone().unwrap_or_default(),
    ]);
    row.as_deref() == Some(row_id) && cohort.as_deref() == Some(cohort_id)
}

fn census_identity_digest(values: &[String]) -> Option<String> {
    canonical_json_sha256(values, "census identity").ok()
}
pub(super) fn census_harness_comparisons(
    cells: &[CensusCell],
    eligible: bool,
) -> Vec<CensusHarnessComparison> {
    if !eligible {
        return Vec::new();
    }
    let mut by_harness = BTreeMap::<&str, Vec<&CensusCell>>::new();
    for cell in cells {
        by_harness
            .entry(cell.harness.as_str())
            .or_default()
            .push(cell);
    }
    by_harness
        .into_iter()
        .filter_map(|(harness, pair)| {
            let raw = pair
                .iter()
                .find(|cell| cell.composition == "controlled_raw")?;
            let enriched = pair
                .iter()
                .find(|cell| cell.composition == "controlled_enriched")?;
            let raw_points = raw
                .task_scores
                .iter()
                .filter_map(|score| {
                    score.task_points.map(|points| {
                        (
                            (
                                score.task_id.as_str(),
                                score.comparison_task_digest.as_str(),
                            ),
                            points,
                        )
                    })
                })
                .collect::<BTreeMap<_, _>>();
            let enriched_points = enriched
                .task_scores
                .iter()
                .filter_map(|score| {
                    score.task_points.map(|points| {
                        (
                            (
                                score.task_id.as_str(),
                                score.comparison_task_digest.as_str(),
                            ),
                            points,
                        )
                    })
                })
                .collect::<BTreeMap<_, _>>();
            let mut task_deltas = raw_points
                .iter()
                .filter_map(|((task_id, comparison_task_digest), raw_points)| {
                    let enriched_points =
                        *enriched_points.get(&(*task_id, *comparison_task_digest))?;
                    Some(CensusTaskPointDelta {
                        task_id: (*task_id).to_string(),
                        raw_points: *raw_points,
                        enriched_points,
                        delta: enriched_points - *raw_points,
                    })
                })
                .collect::<Vec<_>>();
            task_deltas.sort_by(|left, right| left.task_id.cmp(&right.task_id));
            if task_deltas.len() != 3 {
                return None;
            }
            let deltas = task_deltas
                .iter()
                .map(|delta| delta.delta)
                .collect::<Vec<_>>();
            let seed = census_bootstrap_seed(harness);
            let interval = bootstrap_envelope(
                &deltas,
                |values: &[f64]| values.iter().sum::<f64>() / values.len() as f64,
                1_000,
                0.95,
                seed,
                32,
            )?;
            let point_delta = interval.point;
            Some(CensusHarnessComparison {
                harness: harness.to_string(),
                raw_cell_run_id: raw.cell_run_id.clone(),
                enriched_cell_run_id: enriched.cell_run_id.clone(),
                shared_task_count: task_deltas.len(),
                point_delta,
                meets_target: point_delta.abs() >= 1.0,
                task_deltas,
                interval: CensusDeltaInterval {
                    point: interval.point,
                    lower: interval.lower,
                    upper: interval.upper,
                    confidence: 0.95,
                    method: "bootstrap_envelope",
                    interpretation: "descriptive_non_inferential",
                    ensemble: interval.seeds,
                    resamples: interval.resamples,
                    seed,
                },
                noise_floor_verdict: "underpowered",
                winner: None,
            })
        })
        .collect()
}

pub(super) fn census_bootstrap_seed(harness: &str) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(b"harness_census.paired_task_delta.v1:");
    hasher.update(harness.as_bytes());
    let digest = hasher.finalize();
    u64::from_le_bytes(
        digest[..8]
            .try_into()
            .expect("SHA-256 has eight-byte prefix"),
    )
}

pub(super) fn census_task_identity(cell: &CensusCell) -> Vec<(String, String)> {
    cell.task_scores
        .iter()
        .map(|score| (score.task_id.clone(), score.comparison_task_digest.clone()))
        .collect()
}

fn unique_cell_field<F>(cells: &[CensusCell], field: F) -> Option<String>
where
    F: Fn(&CensusCell) -> Option<&str>,
{
    let mut values = cells
        .iter()
        .filter_map(field)
        .filter(|value| !value.is_empty());
    let first = values.next()?.to_string();
    values.all(|value| value == first.as_str()).then_some(first)
}

fn unique_u64_field<F>(cells: &[CensusCell], field: F) -> Option<u64>
where
    F: Fn(&CensusCell) -> Option<u64>,
{
    let mut values = cells.iter().filter_map(field);
    let first = values.next()?;
    values.all(|value| value == first).then_some(first)
}

pub(super) fn census_comparison_id(campaign_id: &str, cells: &[CensusCell]) -> Result<String> {
    let fingerprint = cells
        .iter()
        .map(|cell| {
            serde_json::json!({
                "cell_run_id": &cell.cell_run_id,
                "row_id": &cell.row_id,
                "cohort_id": &cell.cohort_id,
                "task_scores": &cell.task_scores,
            })
        })
        .collect::<Vec<_>>();
    canonical_json_sha256(
        &serde_json::json!([campaign_id, fingerprint]),
        "census comparison",
    )
}

fn legacy_reliability_run_ids(conn: &Connection) -> Result<Vec<String>> {
    let mut statement =
        conn.prepare("SELECT crucible_run_id, receipt_json FROM harness_census_receipts")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut run_ids = Vec::new();
    for row in rows {
        let (run_id, receipt_json) = row?;
        let is_reliability_failure = serde_json::from_str::<Value>(&receipt_json)
            .ok()
            .and_then(|receipt| {
                receipt
                    .get("trial_status")
                    .and_then(Value::as_str)
                    .map(|status| status == "reliability_failure")
            })
            .unwrap_or(false);
        if is_reliability_failure {
            run_ids.push(run_id);
        }
    }
    Ok(run_ids)
}

pub(super) fn ensure_census_receipts_without_run_fk(conn: &Connection) -> Result<()> {
    let has_run_fk = {
        let mut statement = conn.prepare("PRAGMA foreign_key_list(harness_census_receipts)")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(2))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .any(|table| table == "run_records")
    };
    if !has_run_fk {
        return Ok(());
    }
    let index_sql = {
        let mut statement = conn.prepare(
            "SELECT sql FROM sqlite_master \
             WHERE type = 'index' AND tbl_name = 'harness_census_receipts' AND sql IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let trigger_sql = {
        let mut statement = conn.prepare(
            "SELECT sql FROM sqlite_master \
             WHERE type = 'trigger' AND tbl_name = 'harness_census_receipts' AND sql IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let foreign_keys: i64 = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
    if foreign_keys != 0 {
        conn.execute_batch("PRAGMA foreign_keys = OFF")?;
    }
    let migration = (|| -> Result<()> {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        for run_id in legacy_reliability_run_ids(conn)? {
            conn.execute(
                "DELETE FROM prompt_task_results WHERE run_id = ?1",
                params![&run_id],
            )?;
            conn.execute(
                "DELETE FROM harbor_task_results WHERE run_id = ?1",
                params![&run_id],
            )?;
            conn.execute(
                "DELETE FROM run_artifacts WHERE run_id = ?1",
                params![&run_id],
            )?;
            conn.execute(
                "DELETE FROM run_record_materializations WHERE run_id = ?1",
                params![&run_id],
            )?;
            conn.execute(
                "DELETE FROM run_records WHERE run_id = ?1",
                params![&run_id],
            )?;
        }
        conn.execute_batch(
            "ALTER TABLE harness_census_receipts RENAME TO harness_census_receipts_old;
             CREATE TABLE harness_census_receipts_new (
                 crucible_run_id TEXT PRIMARY KEY,
                 trial_id TEXT NOT NULL UNIQUE,
                 campaign_id TEXT NOT NULL,
                 cell_id TEXT,
                 cell_run_id TEXT,
                 task_id TEXT,
                 task_digest TEXT,
                 comparison_task_digest TEXT,
                 task_set_digest TEXT,
                 task_set_size INTEGER,
                 retry_policy_digest TEXT,
                 agent_kwargs_base_digest TEXT,
                 exchange_record_id INTEGER NOT NULL REFERENCES runner_exchange_records(record_id),
                 request_ref TEXT NOT NULL,
                 result_ref TEXT NOT NULL,
                 receipt_json TEXT NOT NULL,
                 created_at_unix_ms INTEGER NOT NULL
             );
             INSERT INTO harness_census_receipts_new (
                 crucible_run_id, trial_id, campaign_id, cell_id, cell_run_id,
                 task_id, task_digest, comparison_task_digest, task_set_digest,
                 task_set_size, retry_policy_digest, agent_kwargs_base_digest,
                 exchange_record_id, request_ref, result_ref, receipt_json, created_at_unix_ms
             ) SELECT
                 crucible_run_id, trial_id, campaign_id, cell_id, cell_run_id,
                 task_id, task_digest, comparison_task_digest, task_set_digest,
                 task_set_size, retry_policy_digest, agent_kwargs_base_digest,
                 exchange_record_id, request_ref, result_ref, receipt_json, created_at_unix_ms
             FROM harness_census_receipts_old;
             DROP TABLE harness_census_receipts_old;
             ALTER TABLE harness_census_receipts_new RENAME TO harness_census_receipts;",
        )?;
        for sql in index_sql.iter().chain(trigger_sql.iter()) {
            conn.execute_batch(sql)?;
        }
        conn.execute_batch("COMMIT")?;
        Ok(())
    })();
    if migration.is_err() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    if foreign_keys != 0 {
        conn.execute_batch("PRAGMA foreign_keys = ON")?;
    }
    migration
}
