use super::*;
#[test]
fn expected_key_scoring_uses_daedalus_span_contract_without_line_tolerance() {
    let expected = ExpectedKey {
        defects: vec![crucible_core::Defect {
            id: "d1".to_string(),
            file: "src/lib.rs".to_string(),
            line_start: 13,
            line_end: 14,
            category: "correctness".to_string(),
            severity: None,
            note: String::new(),
        }],
    };
    let just_outside = KeyFinding {
        file: "src/lib.rs".to_string(),
        line: 12,
        category: "correctness".to_string(),
        severity: String::new(),
        description: "near miss".to_string(),
        source_id: None,
    };
    let grade = crucible_core::score_against_expected_key(&[just_outside], &expected);
    assert_eq!(
        grade,
        crucible_core::SpanGrade {
            matched_ids: Vec::new(),
            missed_ids: vec!["d1".to_string()],
            false_positives: 1,
        }
    );
}
fn task_result(task_id: &str, missed: u64, false_positives: u64) -> TaskResult {
    TaskResult {
        task_id: task_id.to_string(),
        run_id: format!("{task_id}-run"),
        trial: Some(1),
        candidate_id: "incumbent".to_string(),
        candidate_kind: None,
        arena_id: Some("review-arena".to_string()),
        arena_version: Some("v1".to_string()),
        composition_hash: Some("sha256:composition".to_string()),
        key: String::new(),
        findings: 0,
        dropped_invalid: 0,
        matched: 0,
        matched_ids: Vec::new(),
        missed,
        missed_ids: Vec::new(),
        disputed: false_positives,
        false_positives,
        recoverable_misses: 0,
        expected_defects: 0,
        daedalus_reward: None,
        daedalus_recall: None,
        daedalus_false_positives: None,
        error: None,
        scorer_error: None,
        artifacts: None,
        artifact: None,
        receipt_bundle: None,
        receipt_harness: None,
        receipt_model: None,
        receipt_validation: None,
        receipt_trusted_for_posting: None,
    }
}

#[test]
fn key_recall_totals_exclude_mixed_execution_and_scorer_errors() {
    let mut valid = task_result("valid", 0, 0);
    valid.matched = 2;
    valid.expected_defects = 2;
    let mut execution = task_result("execution", 0, 0);
    execution.matched = 99;
    execution.expected_defects = 99;
    execution.error = Some("runner failed".to_string());
    let mut scorer = task_result("scorer", 0, 0);
    scorer.matched = 88;
    scorer.expected_defects = 88;
    scorer.scorer_error = Some("key failed".to_string());

    assert_eq!(
        aggregate_key_recall_totals(&[valid, execution, scorer]),
        (2, 2, 0)
    );
}

#[test]
fn all_daedalus_errors_have_no_quality_denominator_and_execution_precedence() {
    let mut execution = task_result("execution", 0, 0);
    execution.error = Some("runner failed".to_string());
    let mut scorer = task_result("scorer", 0, 0);
    scorer.scorer_error = Some("key failed".to_string());
    assert_eq!(aggregate_key_recall_totals(&[execution, scorer]), (0, 0, 0));

    let trial = DaedalusTrial {
        run_id: "run".to_string(),
        arena_id: Some("arena".to_string()),
        arena_version: Some("v1".to_string()),
        composition_hash: Some("sha256:composition".to_string()),
        task_id: "task".to_string(),
        trial: Some(0),
        candidate_id: "candidate".to_string(),
        candidate_kind: None,
        reward: Some(0.0),
        recall: Some(0.0),
        false_positives: Some(0),
        error: Some("runner failed".to_string()),
        scorer_error: Some("key failed".to_string()),
        findings: None,
        artifacts: None,
    };
    let failure = daedalus_reliability_failure(&trial).expect("execution signal");
    assert_eq!(failure.class, "execution");
    assert_eq!(failure.code, "daedalus_execution_failed");
    assert!(!failure.retryable);
}

#[test]
fn pass_k_counts_tasks_that_fully_matched_on_every_trial() {
    // Two tasks, k=5 trials each: task "a" fully matches all 5 trials;
    // task "b" has one trial with a missed defect. pass^5 = 1/2.
    let mut results = Vec::new();
    for trial in 0..5 {
        let mut a = task_result("a", 0, 0);
        a.trial = Some(trial);
        results.push(a);
        let miss = if trial == 2 { 1 } else { 0 };
        let mut b = task_result("b", miss, 0);
        b.trial = Some(trial);
        results.push(b);
    }
    let pass_k = compute_pass_k(&results)
        .expect("identity validation succeeds")
        .expect("uniform k=5 reports pass^k");
    assert_eq!(pass_k.k, 5);
    assert_eq!(pass_k.score.successes, 1);
    assert_eq!(pass_k.score.n, 2);
    assert_eq!(pass_k.score.metric, "pass_k_task_consistency");
}

#[test]
fn pass_k_counts_a_false_positive_trial_as_not_passed() {
    let mut results = Vec::new();
    for trial in 0..5 {
        let false_positives = u64::from(trial == 4);
        let mut result = task_result("a", 0, false_positives);
        result.trial = Some(trial);
        results.push(result);
    }
    let pass_k = compute_pass_k(&results)
        .expect("identity validation succeeds")
        .expect("uniform k=5 reports pass^k");
    assert_eq!(
        pass_k.score.successes, 0,
        "one FP trial fails the whole task"
    );
    assert_eq!(pass_k.score.n, 1);
}

#[test]
fn pass_k_refuses_duplicate_or_mismatched_trial_identities() {
    let mut duplicate_a = task_result("a", 0, 0);
    duplicate_a.trial = Some(1);
    let mut duplicate_b = task_result("a", 0, 0);
    duplicate_b.trial = Some(1);
    assert!(compute_pass_k(&[duplicate_a, duplicate_b])
        .expect("execution identity is valid")
        .is_none());

    let mut a0 = task_result("a", 0, 0);
    a0.trial = Some(0);
    let mut a1 = task_result("a", 0, 0);
    a1.trial = Some(1);
    let mut b1 = task_result("b", 0, 0);
    b1.trial = Some(1);
    let mut b2 = task_result("b", 0, 0);
    b2.trial = Some(2);
    assert!(compute_pass_k(&[a0, a1, b1, b2])
        .expect("execution identity is valid")
        .is_none());
}

#[test]
fn pass_k_refuses_mixed_arena_versions() {
    let mut first = task_result("a", 0, 0);
    first.trial = Some(0);
    let mut second = task_result("a", 0, 0);
    second.trial = Some(1);
    second.arena_version = Some("v2".to_string());

    let error = compute_pass_k(&[first, second]).expect_err("mixed arena versions refused");
    assert!(
        error.to_string().contains("mixed arena_version"),
        "{error:#}"
    );
}

#[test]
fn pass_k_refuses_mixed_or_missing_composition_hashes() {
    let mut first = task_result("a", 0, 0);
    first.trial = Some(0);
    let mut mixed = task_result("a", 0, 0);
    mixed.trial = Some(1);
    mixed.composition_hash = Some("sha256:other".to_string());
    let error = compute_pass_k(&[first, mixed]).expect_err("mixed compositions refused");
    assert!(
        error.to_string().contains("mixed composition_hash"),
        "{error:#}"
    );

    let mut first = task_result("a", 0, 0);
    first.trial = Some(0);
    let mut missing = task_result("a", 0, 0);
    missing.trial = Some(1);
    missing.composition_hash = None;
    let error = compute_pass_k(&[first, missing]).expect_err("missing composition refused");
    assert!(
        error
            .to_string()
            .contains("missing required composition_hash"),
        "{error:#}"
    );
}

#[test]
fn pass_k_excludes_error_trials_from_repetition_denominators() {
    let mut error = task_result("a", 0, 0);
    error.trial = Some(0);
    error.error = Some("runner failed".to_string());
    let mut dropped = task_result("a", 0, 0);
    dropped.trial = Some(1);
    dropped.dropped_invalid = 1;

    let score = compute_pass_k(&[error, dropped]).expect("identity validation succeeds");
    assert!(
        score.is_none(),
        "one valid trial cannot form a repeated metric"
    );
}

#[test]
fn pass_k_is_none_for_uneven_trial_counts() {
    let mut a0 = task_result("a", 0, 0);
    a0.trial = Some(0);
    let mut a1 = task_result("a", 0, 0);
    a1.trial = Some(1);
    let mut b0 = task_result("b", 0, 0);
    b0.trial = Some(0);
    let results = vec![a0, a1, b0];
    assert!(
        compute_pass_k(&results)
            .expect("identity validation succeeds")
            .is_none(),
        "task a has 2 trials, task b has 1 — no single k to report"
    );
}

#[test]
fn pass_k_is_none_for_a_single_trial_per_task() {
    let results = vec![task_result("a", 0, 0), task_result("b", 0, 0)];
    assert!(
        compute_pass_k(&results)
            .expect("identity validation succeeds")
            .is_none(),
        "k=1 has no repetition to measure consistency over"
    );
}

#[test]
fn pass_at_k_counts_any_successful_trial_per_task() {
    let mut results = Vec::new();
    for trial in 0..3 {
        let mut a = task_result("a", if trial == 1 { 1 } else { 0 }, 0);
        let mut b = task_result("b", 1, 0);
        a.trial = Some(trial);
        b.trial = Some(trial);
        results.push(a);
        results.push(b);
    }
    let score = compute_pass_at_k(&results)
        .expect("identity validation succeeds")
        .expect("uniform repeated tasks report pass@k");
    assert_eq!(score.k, 3);
    assert_eq!(score.score.successes, 1);
    assert_eq!(score.score.n, 2);
    assert_eq!(score.score.metric, "pass_at_k");
}
#[test]
fn pass_at_k_does_not_count_error_trials_as_passes() {
    let mut error_trial = task_result("error", 0, 0);
    error_trial.trial = Some(0);
    error_trial.error = Some("runner failed".to_string());
    let mut scorer_error_trial = task_result("scorer", 0, 0);
    scorer_error_trial.trial = Some(0);
    scorer_error_trial.scorer_error = Some("scorer failed".to_string());
    let mut clean_trial = task_result("clean", 0, 0);
    clean_trial.trial = Some(0);
    let results = vec![error_trial, scorer_error_trial, clean_trial];
    let score = compute_pass_at_k(&results).expect("identity validation succeeds");
    assert!(
        score.is_none(),
        "single trials cannot report pass@k even when rows look clean"
    );
}

#[test]
fn pass_at_k_error_trials_do_not_create_a_success() {
    let mut results = Vec::new();
    for trial in 0..2 {
        let mut failed = task_result("failed", 0, 0);
        failed.trial = Some(trial);
        failed.error = Some("runner failed".to_string());
        let mut scorer = task_result("scorer", 0, 0);
        scorer.trial = Some(trial);
        scorer.scorer_error = Some("scorer failed".to_string());
        results.push(failed);
        results.push(scorer);
    }
    let score = compute_pass_at_k(&results).expect("identity validation succeeds");
    assert!(
        score.is_none(),
        "all reliability trials leave no pass@k denominator"
    );
}
