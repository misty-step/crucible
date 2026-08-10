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
pub const HARBOR_TRIAL_RECEIPT_SCHEMA: &str = "harness_census.trial_receipt.v1";

/// One bounded verifier reward selected from a Harbor trial.
#[derive(Debug, Clone, PartialEq)]
pub struct HarborReward {
    pub value: f64,
    pub breakdown: Value,
}

/// A Harbor execution failure that must not enter a quality denominator.
#[derive(Debug, Clone, PartialEq)]
pub struct HarborReliability {
    pub code: &'static str,
    pub retryable: bool,
    pub detail: Value,
}

/// Canonical semantics for one Harbor reliability code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HarborReliabilityPolicy {
    pub code: &'static str,
    pub class: &'static str,
    pub stage: &'static str,
    pub retryable: bool,
}
/// The two outcome classes a completed Harbor process can produce.
#[derive(Debug, Clone, PartialEq)]
pub enum HarborOutcome {
    Quality(HarborReward),
    Reliability(HarborReliability),
}

/// Return the canonical Harbor code, class, stage, and retry policy.
///
/// Unknown codes are rejected so callers cannot project arbitrary strings into
/// the public reliability surface.
pub fn harbor_reliability_policy(code: &str) -> Option<HarborReliabilityPolicy> {
    let policy = |code, class, stage, retryable| HarborReliabilityPolicy {
        code,
        class,
        stage,
        retryable,
    };
    match code {
        "provider_request_failed" => {
            Some(policy("provider_request_failed", "provider", "run", true))
        }
        "provider_rate_limited" => Some(policy("provider_rate_limited", "provider", "run", true)),
        "provider_authentication_failed" => Some(policy(
            "provider_authentication_failed",
            "provider",
            "run",
            false,
        )),
        "provider_budget_exceeded" => {
            Some(policy("provider_budget_exceeded", "provider", "run", false))
        }
        "provider_policy_refused" => {
            Some(policy("provider_policy_refused", "provider", "run", false))
        }
        "adapter_timeout" => Some(policy("adapter_timeout", "timeout", "run", true)),
        "harbor_timeout" => Some(policy("harbor_timeout", "timeout", "run", true)),
        "verifier_reward_missing" => {
            Some(policy("verifier_reward_missing", "harness", "grade", false))
        }
        "verifier_reward_invalid" => {
            Some(policy("verifier_reward_invalid", "harness", "grade", false))
        }
        "harbor_execution_failed" => {
            Some(policy("harbor_execution_failed", "harness", "run", false))
        }
        "harbor_command_invalid" => {
            Some(policy("harbor_command_invalid", "harness", "launch", false))
        }
        "harbor_job_setup_failed" => Some(policy(
            "harbor_job_setup_failed",
            "harness",
            "launch",
            false,
        )),
        "harbor_spawn_failed" => Some(policy("harbor_spawn_failed", "harness", "launch", false)),
        "harbor_status_failed" => Some(policy("harbor_status_failed", "harness", "collect", false)),
        "harbor_output_failed" => Some(policy("harbor_output_failed", "harness", "collect", false)),
        "harbor_process_failed" => {
            Some(policy("harbor_process_failed", "harness", "collect", false))
        }
        "harbor_trial_missing" => Some(policy("harbor_trial_missing", "harness", "collect", false)),
        "harbor_trial_evidence_unreadable" => Some(policy(
            "harbor_trial_evidence_unreadable",
            "harness",
            "collect",
            false,
        )),
        "harbor_trial_malformed" => Some(policy(
            "harbor_trial_malformed",
            "harness",
            "collect",
            false,
        )),
        "fallback_detected" => Some(policy("fallback_detected", "fallback", "collect", false)),
        "max_turns_exceeded" => Some(policy("max_turns_exceeded", "timeout", "collect", false)),
        "confinement_violation" => Some(policy("confinement_violation", "scope", "collect", false)),
        "response_identity_unverified" => Some(policy(
            "response_identity_unverified",
            "receipt",
            "collect",
            false,
        )),
        "exchange_non_success" => {
            Some(policy("exchange_non_success", "provider", "collect", false))
        }
        _ => None,
    }
}

/// Classify whether a Harbor reliability policy represents runtime work.
pub fn harbor_reliability_is_runtime(class: &str, code: &str, retryable: bool) -> bool {
    matches!(class, "timeout" | "execution" | "runtime")
        || (class == "provider" && retryable)
        || matches!(
            code,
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

/// Resolve Harbor's named or sole verifier reward with one bounded policy.
pub fn harbor_reward(trial: &Value) -> Result<HarborReward, String> {
    let rewards = trial
        .pointer("/verifier_result/rewards")
        .and_then(Value::as_object)
        .ok_or_else(|| "harbor verifier_result.rewards is missing".to_string())?;
    let value = match rewards.get("reward") {
        Some(value) => value,
        None if rewards.len() == 1 => rewards.values().next().expect("one reward"),
        None => {
            return Err(format!(
                "harbor verifier_result.rewards has no reward key and {} entries",
                rewards.len()
            ))
        }
    }
    .as_f64()
    .ok_or_else(|| "harbor primary reward is not numeric".to_string())?;
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(format!("harbor primary reward is outside 0..=1: {value}"));
    }
    Ok(HarborReward {
        value,
        breakdown: Value::Object(rewards.clone()),
    })
}

/// Separate Harbor reliability from verifier-scored quality.
pub fn harbor_outcome(trial: &Value) -> HarborOutcome {
    if let Some(exception) = trial.get("exception_info").filter(|value| !value.is_null()) {
        if let Some(policy) = exception
            .get("reliability_code")
            .and_then(Value::as_str)
            .and_then(harbor_reliability_policy)
        {
            return HarborOutcome::Reliability(HarborReliability {
                code: policy.code,
                retryable: policy.retryable,
                detail: exception.clone(),
            });
        }
        let exception_type = exception
            .get("exception_type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let inferred_code = if exception_type.contains("auth") {
            "provider_authentication_failed"
        } else if exception_type.contains("rate") && exception_type.contains("limit") {
            "provider_rate_limited"
        } else if exception_type.contains("budget") {
            "provider_budget_exceeded"
        } else if exception_type.contains("timeout") || exception_type.contains("deadline") {
            "adapter_timeout"
        } else if exception_type.contains("transport")
            || exception_type.contains("connection")
            || exception_type.contains("provider")
        {
            "provider_request_failed"
        } else if exception_type.contains("reward") && exception_type.contains("notfound") {
            "verifier_reward_missing"
        } else {
            "harbor_execution_failed"
        };
        let policy = harbor_reliability_policy(inferred_code)
            .expect("Harbor exception classification must use a supported code");
        return HarborOutcome::Reliability(HarborReliability {
            code: policy.code,
            retryable: policy.retryable,
            detail: exception.clone(),
        });
    }
    match harbor_reward(trial) {
        Ok(reward) => HarborOutcome::Quality(reward),
        Err(message) => {
            let inferred_code =
                if message.contains("rewards is missing") || message.ends_with("0 entries") {
                    "verifier_reward_missing"
                } else {
                    "verifier_reward_invalid"
                };
            let policy = harbor_reliability_policy(inferred_code)
                .expect("Harbor reward classification must use a supported code");
            HarborOutcome::Reliability(HarborReliability {
                code: policy.code,
                retryable: policy.retryable,
                detail: serde_json::json!({
                    "message": message,
                    "verifier_result": trial.get("verifier_result"),
                }),
            })
        }
    }
}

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
    let outcome = harbor_outcome(trial);
    let reward = match &outcome {
        HarborOutcome::Quality(reward) => Some(reward.value),
        HarborOutcome::Reliability(_) => None,
    };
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
    } else {
        match &outcome {
            HarborOutcome::Quality(_) => (ExchangeStatus::Success, None),
            HarborOutcome::Reliability(failure) => (
                ExchangeStatus::ExecutionError,
                Some(ExchangeError {
                    code: failure.code.to_string(),
                    message: "Harbor reported a reliability failure".to_string(),
                    retryable: failure.retryable,
                    detail: failure.detail.clone(),
                }),
            ),
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_reward_is_reliability_not_quality_failure() {
        let outcome = harbor_outcome(&serde_json::json!({"verifier_result": {"rewards": {}}}));
        let HarborOutcome::Reliability(failure) = outcome else {
            panic!("missing reward was scored")
        };
        assert_eq!(failure.code, "verifier_reward_missing");
    }

    #[test]
    fn malformed_reward_is_reliability_not_quality_failure() {
        let outcome =
            harbor_outcome(&serde_json::json!({"verifier_result": {"rewards": {"reward": "bad"}}}));
        let HarborOutcome::Reliability(failure) = outcome else {
            panic!("malformed reward was scored")
        };
        assert_eq!(failure.code, "verifier_reward_invalid");
    }
}
