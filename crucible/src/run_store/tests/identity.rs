use super::*;

#[test]
fn two_runs_with_different_grader_configs_get_distinct_config_ids() {
    // Same model/temp/max/prompt in every other respect -- only the
    // corpus's declared grading (rubric_hash) differs. A grader change
    // must never masquerade as "the same config" in history/compare.
    let root = temp_dir("scoring-identity");
    let db = root.join("runs.sqlite");
    persist_report(
        &db,
        &prompt_report_with_rubric_hash(&root, "test/model-a", 0, "fnv1a64:contains-check"),
    )
    .expect("persist run with the original grader");

    let list_a = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list runs after first persist");
    let config_id_a = list_a.runs[0].config_id.clone();

    let root_b = temp_dir("scoring-identity-b");
    let mut report_b =
        prompt_report_with_rubric_hash(&root_b, "test/model-a", 0, "fnv1a64:regex-check");
    // Persist into the SAME db as a second run of "the same benchmark".
    report_b.output_dir = root_b.join("test-model-a-v2").display().to_string();
    persist_report(&db, &report_b).expect("persist run with a changed grader");

    let list_after = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list runs after second persist");
    assert_eq!(list_after.runs.len(), 2);
    let config_ids: std::collections::HashSet<&str> = list_after
        .runs
        .iter()
        .map(|run| run.config_id.as_str())
        .collect();
    assert_eq!(
        config_ids.len(),
        2,
        "a grader/rubric change must force a distinct config_id: {config_ids:?}"
    );
    assert!(config_ids.contains(config_id_a.as_str()));
}

#[test]
fn identical_grader_configs_share_the_same_config_id() {
    // Sanity check for the previous test: with NOTHING else different,
    // two runs of the same fixture must land in the same config
    // namespace -- the scoring_id is deterministic, not incidental noise.
    let root = temp_dir("scoring-identity-stable");
    let db = root.join("runs.sqlite");
    persist_report(
        &db,
        &prompt_report_with_rubric_hash(&root, "test/model-a", 0, "fnv1a64:contains-check"),
    )
    .expect("persist first run");

    let root_b = temp_dir("scoring-identity-stable-b");
    let mut report_b =
        prompt_report_with_rubric_hash(&root_b, "test/model-a", 0, "fnv1a64:contains-check");
    report_b.output_dir = root_b.join("second").display().to_string();
    persist_report(&db, &report_b).expect("persist second run");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list runs");
    assert_eq!(list.runs.len(), 2);
    assert_eq!(
        list.runs[0].config_id, list.runs[1].config_id,
        "identical grader configs must share one config_id"
    );
}

#[test]
fn legacy_prompt_without_rubric_hash_keeps_config_id_shape() {
    let root = temp_dir("scoring-identity-legacy");
    let db = root.join("runs.sqlite");
    let report = prompt_report(&root, "test/model-a", true);
    let evidence_path = Path::new(&report.evals[0].artifacts[1]);
    let mut evidence: Value = serde_json::from_str(
        &std::fs::read_to_string(evidence_path).expect("read prompt evidence"),
    )
    .expect("prompt evidence is JSON");
    for task in evidence["tasks"].as_array_mut().expect("task array") {
        task.as_object_mut()
            .expect("task object")
            .remove("rubric_hash");
    }
    std::fs::write(evidence_path, serde_json::to_string(&evidence).unwrap())
        .expect("rewrite legacy prompt evidence");
    persist_report(&db, &report).expect("persist legacy prompt report");

    let runs = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list legacy prompt run");
    assert_eq!(runs.runs.len(), 1);
    assert_eq!(
        runs.runs[0].config_id,
        "prompt:open_router:test/model-a:temp=0:max=8:prompt=fnv1a64:test"
    );
    assert!(!runs.runs[0].config_id.contains(":scoring="));
    assert_eq!(system_prompt_hash(&runs.runs[0].config_id), "fnv1a64:test");
}

#[test]
fn ordinary_system_prompt_changes_definition_digest() {
    let left_root = temp_dir("normalized-system-prompt-left");
    let db = left_root.join("runs.sqlite");
    let left = prompt_report(&left_root, "test/model-a", true);
    write_prompt_spec(Path::new(&left.evals[0].artifacts[0]), "prompt-left");
    persist_report(&db, &left).expect("persist left prompt identity");

    let right_root = temp_dir("normalized-system-prompt-right");
    let right = prompt_report(&right_root, "test/model-a", true);
    write_prompt_spec(Path::new(&right.evals[0].artifacts[0]), "prompt-right");
    persist_report(&db, &right).expect("persist right prompt identity");

    let attempts = ledger::list_attempts(&db, &ledger::AttemptListFilter::default())
        .expect("list prompt identity attempts");
    assert_eq!(attempts.attempts.len(), 2);
    assert_ne!(
        attempts.attempts[0].definition_digest,
        attempts.attempts[1].definition_digest
    );
}

#[test]
fn pass_k_config_identity_does_not_pool_candidate_labels_across_compositions() {
    let root = temp_dir("pass-k-config-identity");
    let db = root.join("runs.sqlite");
    let first = pass_k_report(
        &root.join("first"),
        "same-candidate-label",
        "arena-v1",
        "sha256:composition-a",
        2,
        true,
    );
    persist_report(&db, &first).expect("persist first composition");
    let second = pass_k_report(
        &root.join("second"),
        "same-candidate-label",
        "arena-v2",
        "sha256:composition-b",
        2,
        true,
    );
    persist_report(&db, &second).expect("persist second composition");

    let runs = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("key-recall-v0"),
            ..Default::default()
        },
    )
    .expect("list composition-specific configs");
    assert_eq!(runs.runs.len(), 2);
    assert_ne!(runs.runs[0].config_id, runs.runs[1].config_id);
    assert!(runs
        .runs
        .iter()
        .all(|run| run.config_id.starts_with("same-candidate-label:execution=")));
    let label_only = score_history(&db, "key-recall-v0", "same-candidate-label")
        .expect("querying mutable label alone is allowed but does not pool configs");
    assert!(label_only.points.is_empty());
}

#[test]
fn harness_and_tool_allowlist_are_absent_by_default_and_config_id_is_unchanged() {
    // A run whose evidence predates backlog 027 (no harness/tool_allowlist
    // keys at all — exactly what prompt_report's fixture already writes)
    // must still persist cleanly: the two new fields default to
    // absent/empty and the config_id string is byte-for-byte what it was
    // before this backlog landed, so no existing config identity shifts
    // under a ledger reopen.
    let root = temp_dir("harness-absent");
    let db = root.join("runs.sqlite");
    let report = prompt_report(&root, "test/model-a", true);
    persist_report(&db, &report).expect("persist report without harness/tool_allowlist");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list runs");
    let run = &list.runs[0];
    assert_eq!(run.harness, None);
    assert!(run.tool_allowlist.is_empty());
    assert!(
        !run.config_id.contains("harness=") && !run.config_id.contains("tools="),
        "config identity is unchanged when neither field is recorded: {}",
        run.config_id
    );
    assert!(
        run.config_id.contains("temp=0") && run.config_id.contains("max=8"),
        "existing config_id shape survives unchanged: {}",
        run.config_id
    );
}
