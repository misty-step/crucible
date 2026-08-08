//! Harbor trial receipts projected onto the generic runner exchange.
//!
//! Harbor owns provisioning and verifier semantics. This module validates the
//! identity of a completed trial and adapts its receipt to Crucible's exchange
//! envelope without changing the generic runner contract.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::runner_exchange::{
    finish, identity_mismatch, EvidenceReference, ExchangeError, ExchangeOutput,
    ExchangeResultProvenance, ExchangeStatus, ExchangeUsage, ExchangeValidationError,
    RunnerExchangeRequest, RunnerExchangeResult, RUNNER_EXCHANGE_RESULT_SCHEMA,
};

/// Canonical schema identifier accepted for Harbor trial receipts.
pub const HARBOR_TRIAL_RECEIPT_SCHEMA: &str = "harness_census.harbor_trial.v1";

/// Validate the Harbor identity fields required before a completed trial can
/// become a normal census receipt. Harbor remains the source of task outcome;
/// Crucible binds the campaign and trial identity at this boundary.
pub fn validate_harbor_trial_identity(
    request: &RunnerExchangeRequest,
    trial: &Value,
) -> Result<(), Vec<ExchangeValidationError>> {
    let mut errors = Vec::new();
    if trial.get("schema_version").and_then(Value::as_str) != Some(HARBOR_TRIAL_RECEIPT_SCHEMA) {
        errors.push(ExchangeValidationError::new(
            "schema_mismatch",
            "trial.schema_version",
            format!(
                "expected schema {HARBOR_TRIAL_RECEIPT_SCHEMA:?}, got {:?}",
                trial.get("schema_version").and_then(Value::as_str)
            ),
        ));
    }
    if trial.get("task_name").and_then(Value::as_str) != Some(request.task_id.as_str()) {
        identity_mismatch(&mut errors, "trial.task_name");
    }
    for field in [
        "trial_id",
        "crucible_run_id",
        "campaign_id",
        "stage_manifest_digest",
    ] {
        if trial
            .get(field)
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            errors.push(ExchangeValidationError::new(
                "missing_trial_identity",
                &format!("trial.{field}"),
                "Harbor trial identity is required before persistence",
            ));
        }
    }
    finish(errors)
}

/// Adapt one Harbor trial receipt into the existing runner exchange result envelope.
///
/// Harbor remains responsible for provisioning and verifier semantics. This
/// adapter only projects an already completed trial onto Crucible's exchange
/// envelope; it does not claim that the live Harbor runner emits this result.
pub fn harbor_task_result_to_exchange(
    request: &RunnerExchangeRequest,
    trial: &Value,
    evidence: Vec<EvidenceReference>,
    usage: Option<ExchangeUsage>,
    provenance: ExchangeResultProvenance,
) -> RunnerExchangeResult {
    let mut adapter_payload = serde_json::json!({"harbor_trial": trial});
    let reward = trial
        .pointer("/verifier_result/rewards/reward")
        .and_then(Value::as_f64)
        .or_else(|| {
            trial
                .pointer("/verifier_result/rewards")
                .and_then(Value::as_object)
                .filter(|rewards| rewards.len() == 1)
                .and_then(|rewards| rewards.values().next())
                .and_then(Value::as_f64)
        });
    let task_name = trial.get("task_name").and_then(Value::as_str);
    let (status, error) = if task_name != Some(request.task_id.as_str()) {
        (
            ExchangeStatus::MalformedOutput,
            Some(ExchangeError {
                code: "harbor_task_mismatch".to_string(),
                message: "Harbor receipt task identity does not match the exchange request"
                    .to_string(),
                retryable: false,
                detail: serde_json::json!({
                    "expected_task_id": request.task_id,
                    "receipt_task_name": task_name,
                }),
            }),
        )
    } else if let Some(exception) = trial.get("exception_info").filter(|value| !value.is_null()) {
        (
            ExchangeStatus::ExecutionError,
            Some(ExchangeError {
                code: "harbor_exception".to_string(),
                message: "Harbor reported an agent or environment exception".to_string(),
                retryable: true,
                detail: exception.clone(),
            }),
        )
    } else if reward.is_none() {
        (
            ExchangeStatus::MalformedOutput,
            Some(ExchangeError {
                code: "harbor_reward_missing".to_string(),
                message: "Harbor trial has no unambiguous verifier reward".to_string(),
                retryable: false,
                detail: trial.get("verifier_result").cloned().unwrap_or(Value::Null),
            }),
        )
    } else {
        (ExchangeStatus::Success, None)
    };
    if let Some(reward) = reward {
        adapter_payload["reward"] = serde_json::json!(reward);
        adapter_payload["passed"] = serde_json::json!(reward >= 1.0);
    }
    let output = if status == ExchangeStatus::Success {
        evidence
            .iter()
            .find(|item| item.kind == "final_state")
            .or_else(|| evidence.first())
            .map(|primary| ExchangeOutput {
                summary: "Harbor trial completed".to_string(),
                primary_artifact: primary.path.clone(),
                metadata: serde_json::json!({
                    "reward": reward,
                    "task_name": trial.get("task_name")
                }),
            })
    } else {
        None
    };
    let (status, error) = if status == ExchangeStatus::Success && output.is_none() {
        (
            ExchangeStatus::MalformedOutput,
            Some(ExchangeError {
                code: "missing_final_state".to_string(),
                message: "Harbor success requires at least one referenced evidence artifact"
                    .to_string(),
                retryable: false,
                detail: Value::Null,
            }),
        )
    } else {
        (status, error)
    };
    RunnerExchangeResult {
        schema_version: RUNNER_EXCHANGE_RESULT_SCHEMA.to_string(),
        exchange_id: request.exchange_id.clone(),
        adapter: request.adapter.clone(),
        candidate: request.candidate.clone(),
        status,
        output,
        evidence,
        usage,
        error,
        provenance,
        adapter_payload,
        extra: BTreeMap::new(),
    }
}
