use super::*;
use crate::run_store::ledger::attempts::{finalize_attempt, register_attempt};
use crate::run_store::ledger::tests::{completed, registration, scratch};
use crate::run_store::ledger::TerminalOutcome;

#[test]
fn list_filters_every_operational_attempt_dimension() {
    let root = scratch("filters");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();

    let mut failed_registration = registration.clone();
    failed_registration.identity.attempt_id = "attempt-2".to_string();
    failed_registration.identity.idempotency_key = "key-2".to_string();
    register_attempt(&db, &failed_registration).unwrap();
    let failed = TerminalOutcome {
        status: "invalid".to_string(),
        outcome: "unknown".to_string(),
        quality_eligible: false,
        failure_class: Some("infrastructure".to_string()),
        failure_code: Some("provider_timeout".to_string()),
        ..TerminalOutcome::default()
    };
    finalize_attempt(&db, &failed_registration, &failed, &root).unwrap();

    let list = list_attempts(
        &db,
        &AttemptListFilter {
            eval_id: Some("eval".to_string()),
            benchmark_id: Some("bench".to_string()),
            task_id: Some("task".to_string()),
            model: Some("model".to_string()),
            harness: Some("harness".to_string()),
            composition: Some("full".to_string()),
            source: Some("test".to_string()),
            status: Some("completed".to_string()),
            outcome: Some("pass".to_string()),
            judge_calibration_status: Some("unlocked".to_string()),
            min_score: Some(0.9),
            max_score: Some(1.0),
            decision: Some("shi".to_string()),
            min_cost_usd: Some(0.2),
            max_cost_usd: Some(0.3),
            source_repo: Some("misty-step/crucible".to_string()),
            source_revision: Some("0123456789abcdef".to_string()),
            quality_eligible: Some(true),
            ..AttemptListFilter::default()
        },
    )
    .unwrap();
    assert_eq!(list.attempts.len(), 1);
    let attempt = &list.attempts[0];
    assert_eq!(attempt.composition.as_deref(), Some("full"));
    assert_eq!(
        attempt.judge_calibration_status.as_deref(),
        Some("unlocked")
    );
    assert_eq!(attempt.score, Some(1.0));
    assert_eq!(attempt.cost_usd, Some(0.25));
    assert_eq!(attempt.decision.as_deref(), Some("ship"));
    assert_eq!(attempt.source_repo.as_deref(), Some("misty-step/crucible"));

    let failures = list_attempts(
        &db,
        &AttemptListFilter {
            failure_class: Some("infrastructure".to_string()),
            ..AttemptListFilter::default()
        },
    )
    .unwrap();
    assert_eq!(failures.attempts.len(), 1);
    assert_eq!(
        failures.attempts[0].failure_code.as_deref(),
        Some("provider_timeout")
    );
}

#[test]
fn requested_and_observed_identity_filters_do_not_alias() {
    let root = scratch("identity-attribution");
    let db = root.join("ledger.sqlite");
    let mut registration = registration(&root);
    registration.treatment.model_name = Some("requested-model".to_string());
    registration.treatment.harness_name = Some("requested-harness".to_string());
    registration.treatment.composition = Some("requested-composition".to_string());
    register_attempt(&db, &registration).unwrap();
    let mut outcome = completed(&root);
    outcome.observed_model_name = Some("observed-model".to_string());
    outcome.observed_harness_name = Some("observed-harness".to_string());
    outcome.observed_composition = Some("observed-composition".to_string());
    finalize_attempt(&db, &registration, &outcome, &root).unwrap();

    let all = list_attempts(&db, &AttemptListFilter::default()).unwrap();
    assert_eq!(all.attempts.len(), 1);
    let row = &all.attempts[0];
    assert_eq!(row.model.as_deref(), Some("requested-model"));
    assert_eq!(row.harness.as_deref(), Some("requested-harness"));
    assert_eq!(row.composition.as_deref(), Some("requested-composition"));
    assert_eq!(row.observed_model.as_deref(), Some("observed-model"));
    assert_eq!(row.observed_harness.as_deref(), Some("observed-harness"));
    assert_eq!(
        row.observed_composition.as_deref(),
        Some("observed-composition")
    );

    assert_eq!(
        list_attempts(
            &db,
            &AttemptListFilter {
                model: Some("requested-model".to_string()),
                ..AttemptListFilter::default()
            }
        )
        .unwrap()
        .attempts
        .len(),
        1
    );
    assert_eq!(
        list_attempts(
            &db,
            &AttemptListFilter {
                model: Some("observed-model".to_string()),
                ..AttemptListFilter::default()
            }
        )
        .unwrap()
        .attempts
        .len(),
        0
    );
    assert_eq!(
        list_attempts(
            &db,
            &AttemptListFilter {
                observed_model: Some("observed-model".to_string()),
                observed_harness: Some("observed-harness".to_string()),
                observed_composition: Some("observed-composition".to_string()),
                ..AttemptListFilter::default()
            }
        )
        .unwrap()
        .attempts
        .len(),
        1
    );
}
#[test]
fn list_preserves_fractional_millisecond_bounds_and_order() {
    let root = scratch("fractional-time");
    let db = root.join("ledger.sqlite");
    for millis in ["900", "500", "100"] {
        let mut registration = registration(&root);
        registration.identity.attempt_id = format!("attempt-{millis}");
        registration.identity.idempotency_key = format!("key-{millis}");
        register_attempt(&db, &registration).unwrap();
        let mut outcome = completed(&root);
        outcome.started_at = Some(format!("1970-01-01T00:00:00.{millis}Z"));
        finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    }
    let bounded = list_attempts(
        &db,
        &AttemptListFilter {
            from_unix_ms: Some(500),
            until_unix_ms: Some(900),
            ..AttemptListFilter::default()
        },
    )
    .unwrap();
    assert_eq!(
        bounded
            .attempts
            .iter()
            .map(|attempt| attempt.attempt_id.as_str())
            .collect::<Vec<_>>(),
        vec!["attempt-900", "attempt-500"]
    );
    let exact = list_attempts(
        &db,
        &AttemptListFilter {
            from_unix_ms: Some(900),
            until_unix_ms: Some(900),
            ..AttemptListFilter::default()
        },
    )
    .unwrap();
    assert_eq!(exact.attempts[0].attempt_id, "attempt-900");
    let lower = list_attempts(
        &db,
        &AttemptListFilter {
            until_unix_ms: Some(100),
            ..AttemptListFilter::default()
        },
    )
    .unwrap();
    assert_eq!(lower.attempts[0].attempt_id, "attempt-100");
}
