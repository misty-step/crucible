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

    let outcome = direct_harbor_outcome(&request, &result, &receipt, Vec::new())
        .expect("valid direct Harbor outcome");
    assert_eq!(outcome.status(), "failed");
    assert_eq!(outcome.failure_class(), Some("harness"));
    assert_eq!(outcome.failure_code(), Some("harbor_execution_failed"));
    assert_eq!(outcome.retryable(), Some(true));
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

    let outcome = direct_harbor_outcome(&request, &result, &receipt, Vec::new())
        .expect("valid direct Harbor outcome");
    assert_eq!(outcome.status(), "invalid");
    assert_eq!(outcome.failure_class(), Some("scope"));
    assert_eq!(outcome.failure_code(), Some("confinement_violation"));
    assert_eq!(outcome.retryable(), Some(false));
}
