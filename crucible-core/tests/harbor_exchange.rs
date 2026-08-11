use crucible_core::{
    harbor_outcome, harbor_reliability_is_runtime, harbor_reliability_policy, harbor_reward,
    harbor_task_result_to_exchange, validate_harbor_trial_identity, EvidenceReference,
    ExchangeResultProvenance, ExchangeStatus, ExchangeUsage, HarborOutcome, RunnerExchangeRequest,
};

fn harbor_request() -> RunnerExchangeRequest {
    serde_json::from_str(include_str!("fixtures/runner-exchange/harbor-request.json"))
        .expect("Harbor request fixture parses")
}

#[test]
fn harbor_trial_identity_requires_census_fields() {
    let request = harbor_request();
    let mut trial = serde_json::json!({
        "schema_version": "harness_census.trial_receipt.v1",
        "task_name": "build-publication-assistant",
        "trial_id": "trial-001",
        "crucible_run_id": "run-001",
        "campaign_id": "campaign-001",
        "stage_manifest_digest": "sha256:stage",
    });
    validate_harbor_trial_identity(&request, &trial).expect("complete Harbor identity validates");

    trial
        .as_object_mut()
        .expect("trial object")
        .remove("campaign_id");
    let errors = validate_harbor_trial_identity(&request, &trial)
        .expect_err("missing campaign identity must fail");
    assert!(errors
        .iter()
        .any(|error| error.field == "trial.campaign_id"));
}

#[test]
fn harbor_trial_identity_rejects_unsupported_schema() {
    let request = harbor_request();
    let trial = serde_json::json!({
        "schema_version": "harness_census.trial_receipt.v2",
        "task_name": "build-publication-assistant",
        "trial_id": "trial-001",
        "crucible_run_id": "run-001",
        "campaign_id": "campaign-001",
        "stage_manifest_digest": "sha256:stage",
    });
    let errors = validate_harbor_trial_identity(&request, &trial)
        .expect_err("unsupported Harbor trial schema must fail");
    assert!(errors
        .iter()
        .any(|error| { error.code == "schema_mismatch" && error.field == "trial.schema_version" }));
}

#[test]
fn harbor_trial_receipt_projects_onto_existing_exchange() {
    let request = harbor_request();
    let trial = serde_json::json!({
        "task_name": "build-publication-assistant",
        "verifier_result": {"rewards": {"reward": 1.0}},
        "exception_info": null
    });
    let mut evidence = vec![EvidenceReference {
        kind: "final_state".to_string(),
        path: "artifacts/final-state.tar.zst".to_string(),
        sha256: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_string(),
        media_type: "application/zstd".to_string(),
    }];
    evidence.push(EvidenceReference {
        kind: "transcript".to_string(),
        path: "artifacts/transcript.jsonl".to_string(),
        sha256: "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff".to_string(),
        media_type: "application/x-ndjson".to_string(),
    });
    let result = harbor_task_result_to_exchange(
        &request,
        &trial,
        evidence,
        Some(ExchangeUsage {
            input_tokens: None,
            output_tokens: None,
            cache_tokens: None,
            cost_usd: Some(0.0),
            latency_ms: 10,
        }),
        ExchangeResultProvenance {
            response_model: Some("gpt-5.6-sol-2026-07-01".to_string()),
            started_at: "2026-07-13T20:38:12Z".to_string(),
            finished_at: "2026-07-13T20:38:44Z".to_string(),
        },
    );
    result
        .validate_against(&request)
        .expect("adapter result conforms");
    assert_eq!(result.status, ExchangeStatus::Success);
    assert_eq!(
        result.output.expect("output").primary_artifact,
        "artifacts/final-state.tar.zst"
    );
    assert_eq!(result.adapter_payload["passed"], true);
}

#[test]
fn harbor_trial_receipt_refuses_a_different_task_identity() {
    let request = harbor_request();
    let trial = serde_json::json!({
        "task_name": "different-task",
        "verifier_result": {"rewards": {"reward": 1.0}},
        "exception_info": null
    });
    let result = harbor_task_result_to_exchange(
        &request,
        &trial,
        Vec::new(),
        None,
        ExchangeResultProvenance {
            response_model: None,
            started_at: "2026-07-13T20:38:12Z".to_string(),
            finished_at: "2026-07-13T20:38:44Z".to_string(),
        },
    );

    assert_eq!(result.status, ExchangeStatus::MalformedOutput);
    assert_eq!(result.error.expect("error").code, "harbor_task_mismatch");
}

#[test]
fn harbor_reward_accepts_named_and_sole_bounded_rewards() {
    let named = serde_json::json!({"verifier_result": {"rewards": {"reward": 0.5, "style": 1.0}}});
    let sole = serde_json::json!({"verifier_result": {"rewards": {"custom": 1.0}}});
    assert_eq!(harbor_reward(&named).expect("named reward").value, 0.5);
    assert_eq!(harbor_reward(&sole).expect("sole reward").value, 1.0);
}

#[test]
fn harbor_reward_refuses_ambiguous_non_numeric_and_unbounded_values() {
    for trial in [
        serde_json::json!({"verifier_result": {"rewards": {"speed": 0.5, "quality": 1.0}}}),
        serde_json::json!({"verifier_result": {"rewards": {"reward": "one"}}}),
        serde_json::json!({"verifier_result": {"rewards": {"reward": 1.1}}}),
        serde_json::json!({"verifier_result": {"rewards": {}}}),
    ] {
        assert!(harbor_reward(&trial).is_err(), "{trial}");
    }
}

#[test]
fn harbor_outcome_classifies_timeouts_and_invalid_rewards_as_reliability() {
    let timeout = serde_json::json!({
        "exception_info": {
            "exception_type": "AgentTimeoutError",
            "exception_message": "deadline"
        }
    });
    let invalid = serde_json::json!({"verifier_result": {"rewards": {}}});
    let HarborOutcome::Reliability(timeout) = harbor_outcome(&timeout) else {
        panic!("timeout must be reliability")
    };
    assert_eq!(timeout.code, "adapter_timeout");
    assert!(timeout.retryable);
    let HarborOutcome::Reliability(invalid) = harbor_outcome(&invalid) else {
        panic!("invalid verifier output must be reliability")
    };
    assert_eq!(invalid.code, "verifier_reward_missing");
    assert!(!invalid.retryable);
}

#[test]
fn harbor_explicit_reliability_codes_survive_public_projection() {
    let request = harbor_request();
    for (code, expected_code, expected_retryable) in [
        ("adapter_timeout", "adapter_timeout", true),
        ("harbor_job_setup_failed", "harbor_job_setup_failed", false),
        ("harbor_trial_missing", "harbor_trial_missing", false),
        ("not_a_supported_code", "harbor_execution_failed", false),
    ] {
        let trial = serde_json::json!({
            "task_name": "build-publication-assistant",
            "exception_info": {
                "exception_type": "HarborReliabilityFailure",
                "reliability_code": code
            }
        });
        let result = harbor_task_result_to_exchange(
            &request,
            &trial,
            Vec::new(),
            None,
            ExchangeResultProvenance {
                response_model: None,
                started_at: "2026-07-13T20:38:12Z".to_string(),
                finished_at: "2026-07-13T20:38:44Z".to_string(),
            },
        );
        assert_eq!(result.status, ExchangeStatus::ExecutionError);
        let error = result.error.expect("reliability error");
        assert_eq!(error.code, expected_code);
        assert_eq!(error.retryable, expected_retryable);
    }
}

#[test]
fn harbor_exchange_exposes_reliability_without_a_quality_reward() {
    let request = harbor_request();
    let trial = serde_json::json!({
        "task_name": "build-publication-assistant",
        "exception_info": {
            "exception_type": "RateLimitError",
            "exception_message": "retry later"
        }
    });
    let result = harbor_task_result_to_exchange(
        &request,
        &trial,
        Vec::new(),
        None,
        ExchangeResultProvenance {
            response_model: None,
            started_at: "2026-07-13T20:38:12Z".to_string(),
            finished_at: "2026-07-13T20:38:44Z".to_string(),
        },
    );
    assert_eq!(result.status, ExchangeStatus::ExecutionError);
    let error = result.error.expect("reliability error");
    assert_eq!(error.code, "provider_rate_limited");
    assert!(error.retryable);
    assert!(result.adapter_payload.get("reward").is_none());
}

#[test]
fn provider_policy_refusal_is_provider_run_and_non_retryable() {
    let policy = harbor_reliability_policy("provider_policy_refused")
        .expect("canonical provider policy refusal");
    assert_eq!(policy.code, "provider_policy_refused");
    assert_eq!(
        (policy.class, policy.stage, policy.retryable),
        ("provider", "run", false)
    );
}

fn assert_policy(
    code: &'static str,
    class: &'static str,
    stage: &'static str,
    retryable: bool,
    runtime: bool,
) {
    let policy = harbor_reliability_policy(code).expect("canonical policy");
    assert_eq!(
        (
            policy.code,
            policy.class,
            policy.stage,
            policy.retryable,
            policy.quality_eligible,
            policy.runtime,
        ),
        (code, class, stage, retryable, false, runtime),
        "{code}"
    );
    assert_eq!(
        harbor_reliability_is_runtime(class, code, retryable),
        runtime,
        "{code}"
    );
}

#[test]
fn harbor_reliability_policy_preserves_every_code_result() {
    assert_policy("provider_request_failed", "provider", "run", true, true);
    assert_policy("provider_rate_limited", "provider", "run", true, true);
    assert_policy(
        "provider_authentication_failed",
        "provider",
        "run",
        false,
        false,
    );
    assert_policy("provider_budget_exceeded", "provider", "run", false, false);
    assert_policy("provider_policy_refused", "provider", "run", false, false);
    assert_policy("adapter_timeout", "timeout", "run", true, true);
    assert_policy("harbor_timeout", "timeout", "run", true, true);
    assert_policy("verifier_reward_missing", "harness", "grade", false, false);
    assert_policy("verifier_reward_invalid", "harness", "grade", false, false);
    assert_policy("harbor_execution_failed", "harness", "run", false, true);
    assert_policy("harbor_command_invalid", "harness", "launch", false, false);
    assert_policy("harbor_job_setup_failed", "harness", "launch", false, true);
    assert_policy("harbor_spawn_failed", "harness", "launch", false, true);
    assert_policy("harbor_status_failed", "harness", "collect", false, true);
    assert_policy("harbor_output_failed", "harness", "collect", false, true);
    assert_policy("harbor_process_failed", "harness", "collect", false, true);
    assert_policy("harbor_trial_missing", "harness", "collect", false, true);
    assert_policy(
        "harbor_trial_evidence_unreadable",
        "harness",
        "collect",
        false,
        true,
    );
    assert_policy("harbor_trial_malformed", "harness", "collect", false, false);
    assert_policy("fallback_detected", "fallback", "collect", false, false);
    assert_policy("max_turns_exceeded", "timeout", "collect", false, true);
    assert_policy("confinement_violation", "scope", "collect", false, false);
    assert_policy(
        "response_identity_unverified",
        "receipt",
        "collect",
        false,
        false,
    );
    assert_policy("exchange_non_success", "provider", "collect", false, false);
}

#[test]
fn runtime_classification_preserves_unknown_ordinary_codes() {
    assert!(harbor_reliability_is_runtime(
        "execution",
        "daedalus_execution_failed",
        false
    ));
    assert!(harbor_reliability_is_runtime(
        "provider",
        "provider_unlisted",
        true
    ));
    assert!(!harbor_reliability_is_runtime(
        "provider",
        "provider_unlisted",
        false
    ));
    assert!(!harbor_reliability_is_runtime(
        "receipt",
        "receipt_unlisted",
        true
    ));
}
