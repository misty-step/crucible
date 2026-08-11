use super::*;

#[test]
fn compares_complete_harbor_cells_with_matching_non_three_task_sets() {
    let root = temp_dir("compare-harbor-non-three");
    let db = root.join("runs.sqlite");
    persist_report(
        &db,
        &harbor_report(&root, "oracle", "crucible-smoke", false),
    )
    .expect("persist left Harbor run");
    persist_report(&db, &harbor_report(&root, "oracle", "crucible-smoke", true))
        .expect("persist right Harbor run");
    let runs = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("harbor-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list Harbor runs");
    let left_run = runs
        .runs
        .iter()
        .find(|run| run.successes == 0)
        .expect("left Harbor run")
        .run_id
        .clone();
    let right_run = runs
        .runs
        .iter()
        .find(|run| run.successes == 1)
        .expect("right Harbor run")
        .run_id
        .clone();

    let conn = open_initialized(&db).expect("open Harbor comparison ledger");
    for (run_id, config_id, cell_id, composition, created_at) in [
        (
            &left_run,
            "harbor:non-three:left",
            "left-cell",
            "compose-a",
            1i64,
        ),
        (
            &right_run,
            "harbor:non-three:right",
            "right-cell",
            "compose-b",
            2i64,
        ),
    ] {
        let cell_run_id = format!("identity-campaign--{cell_id}");
        conn.execute(
            "UPDATE run_records
                 SET config_id = ?1, cell_id = ?2, cell_run_id = ?3,
                     task_set_size = 4, cell_status = 'complete'
                 WHERE run_id = ?4",
            params![config_id, cell_id, cell_run_id, run_id],
        )
        .expect("mark Harbor run as a complete four-task cell");
        conn.execute(
            "INSERT INTO runner_exchange_records (
                    invocation_id, exchange_id, task_id, repo, git_sha,
                    adapter_name, adapter_version, adapter_digest, candidate_kind,
                    harness, harness_version, status, started_at, finished_at,
                    request_json, result_json, created_at_unix_ms
                ) VALUES (?1, ?2, 'crucible-smoke', 'repo', 'sha', 'adapter', '1',
                    'adapter', 'agent', 'oracle', '17.2.11', 'success', 'start',
                    'finish', '{}', '{}', ?3)",
            params![
                format!("invocation-{run_id}"),
                format!("exchange-{run_id}"),
                created_at,
            ],
        )
        .expect("insert Harbor exchange identity");
        let exchange_record_id = conn.last_insert_rowid();
        let mut receipt = serde_json::to_value(identity_receipt()).unwrap();
        receipt["crucible_run_id"] = Value::String(run_id.clone());
        receipt["cell_id"] = Value::String(cell_id.to_string());
        receipt["cell_run_id"] = Value::String(cell_run_id.clone());
        receipt["composition"] = Value::String(composition.to_string());
        receipt["task_set_size"] = Value::Number(4.into());
        receipt["task_id"] = Value::String("crucible-smoke".to_string());
        receipt["trial_id"] = Value::String(format!("trial-{run_id}"));
        receipt["comparison_task_digest"] = Value::Null;
        conn.execute(
            "INSERT INTO harness_census_receipts (
                    crucible_run_id, trial_id, campaign_id, cell_id, cell_run_id,
                    task_id, task_digest, comparison_task_digest, task_set_digest,
                    task_set_size, retry_policy_digest, agent_kwargs_base_digest,
                    exchange_record_id, request_ref, result_ref, receipt_json,
                    created_at_unix_ms
                ) VALUES (?1, ?2, 'identity-campaign', ?3, ?4, 'crucible-smoke',
                    'sha256:task', NULL, 'sha256:task-set', 4, 'sha256:retry',
                    'sha256:kwargs-base', ?5, 'request', 'result', ?6, ?7)",
            params![
                run_id,
                format!("trial-{run_id}"),
                cell_id,
                cell_run_id,
                exchange_record_id,
                serde_json::to_string(&receipt).unwrap(),
                created_at,
            ],
        )
        .expect("insert non-three Harbor census receipt");
    }
    drop(conn);

    let comparison = compare_configs(
        &db,
        "harbor-smoke-v0",
        "harbor:non-three:left",
        "harbor:non-three:right",
        0.05,
        false,
    )
    .expect("compare valid non-three Harbor cells");
    assert_eq!(comparison.comparison_kind, "paired_mcnemar");
    assert_eq!(comparison.common_tasks, 1);
    assert!(comparison.paired.is_some());
}

#[test]
fn census_cell_accepts_three_terminal_quality_outcomes() {
    let receipt = |index: usize, quality_failure: bool| {
        let mut receipt = serde_json::json!({
            "campaign_id": "campaign",
            "cell_id": "harness-raw",
            "cell_run_id": "run-harness-raw",
            "cell_kind": "controlled",
            "harness": "harness",
            "harness_version": "v1",
            "composition": "controlled_raw",
            "row_id": "row",
            "cohort_id": "cohort",
            "model_requested": "openrouter/model",
            "effort_requested": "high",
            "provider_route_resolved": "openrouter/model",
            "provider_effort_resolved": "high",
            "stage_manifest_digest": "stage",
            "task_set_digest": "task-set",
            "task_set_size": 3,
            "retry_policy_digest": "retry",
            "agent_kwargs_base_digest": "base",
            "profile_digest": "profile",
            "context_digest": "context",
            "skill_digest": "skill",
            "mcp_digest": "mcp",
            "tool_manifest_digest": "tools",
            "network_mode": "public",
            "transport_network_mode": "allowlist",
            "network_enforcement": "docker_internal_mint_gateway",
            "task_network_enforcement": "docker_internal_network",
            "adapter_digest": "adapter",
            "agent_kwargs_digest": "kwargs",
            "composition_digest": "composition",
            "agent_allowed_hosts_digest": "hosts",
            "task_id": format!("fixture-{index}"),
            "trial_id": format!("trial-{index}"),
            "task_digest": format!("task-digest-{index}"),
            "comparison_task_digest": format!("comparison-{index}"),
            "trial_status": if quality_failure {
                "quality_failure"
            } else {
                "success"
            },
            "hard_pass": !quality_failure,
            "task_points": if quality_failure { 0.0 } else { 1.0 },
        });
        let object = receipt.as_object_mut().expect("receipt object");
        for (field, value) in [
            ("dockerfile_digest", "dockerfile"),
            ("gateway_digest", "gateway"),
            ("gateway_dockerfile_digest", "gateway-dockerfile"),
            ("compose_digest", "compose"),
        ] {
            object.insert(field.to_string(), Value::String(value.to_string()));
        }
        receipt
    };
    let input = CensusCellInput {
        receipts: (0..3).map(|index| receipt(index, false)).collect(),
        trusted: Some(true),
        cell_status: Some("complete".to_string()),
        successes: Some(3),
        n: Some(3),
        point: Some(1.0),
        lower: Some(0.438),
        upper: Some(1.0),
        confidence: Some(0.95),
        method: Some("wilson".to_string()),
    };
    let cell = census_cell_from_input("run-harness-raw".to_string(), input);
    assert!(cell.eligible);
    let mut mixed = cell.clone();
    mixed.task_scores[2].comparison_task_digest = "mixed-task-set".to_string();
    assert_ne!(census_task_identity(&cell), census_task_identity(&mixed));
    let mut execution_drift = cell.clone();
    execution_drift.task_scores[2].task_digest = "different-execution-digest".to_string();
    assert_eq!(
        census_task_identity(&cell),
        census_task_identity(&execution_drift)
    );
    let mut cells = Vec::new();
    for harness in ["harness-a", "harness-b", "harness-c"] {
        for (composition, digest) in [
            ("controlled_raw", "raw-composition"),
            ("controlled_enriched", "enriched-composition"),
        ] {
            let mut candidate = cell.clone();
            candidate.harness = harness.to_string();
            candidate.composition = composition.to_string();
            candidate.composition_digest = digest.to_string();
            candidate.adapter_digest = format!("adapter-{harness}");
            candidate.harness_version = format!("{harness}-v1");
            candidate.cell_run_id = format!("run-{harness}-{composition}");
            candidate.row_id = Some(format!("row-{harness}-{composition}"));
            if composition == "controlled_enriched" {
                candidate.task_scores[2].trial_status = "quality_failure".to_string();
                candidate.task_scores[2].hard_pass = Some(false);
                candidate.task_scores[2].task_points = Some(0.0);
                candidate.successes = 2;
                candidate.point = Some(2.0 / 3.0);
            }
            cells.push(candidate);
        }
    }
    assert_eq!(cells.len(), 6);
    assert!(cells.iter().all(|candidate| candidate.eligible));
    let mut profile_mismatch = cells.clone();
    profile_mismatch[1].profile_digest = "different-profile".to_string();
    assert!(!census_pair_identity_match(&profile_mismatch));
    let comparisons = census_harness_comparisons(&cells, true);
    assert_eq!(comparisons.len(), 3);
    assert!(comparisons.iter().all(|comparison| {
        comparison.interval.interpretation == "descriptive_non_inferential"
            && comparison.winner.is_none()
            && comparison.shared_task_count == 3
            && comparison.point_delta.abs() > 0.0
            && !comparison.meets_target
    }));
    let pair_json = serde_json::to_value(&comparisons[0]).expect("serialize census pair");
    assert_eq!(pair_json["meets_target"], false);

    let input = CensusCellInput {
        receipts: (0..3).map(|index| receipt(index, index == 2)).collect(),
        trusted: Some(true),
        cell_status: Some("complete".to_string()),
        successes: Some(2),
        n: Some(3),
        point: Some(2.0 / 3.0),
        lower: Some(0.208),
        upper: Some(0.939),
        confidence: Some(0.95),
        method: Some("wilson".to_string()),
    };
    let cell = census_cell_from_input("run-harness-raw".to_string(), input);
    assert!(cell.eligible);
    assert_eq!(cell.task_scores[2].trial_status, "quality_failure");
    assert_eq!(cell.task_scores[2].hard_pass, Some(false));
    let mut reliability = receipt(0, false);
    reliability["trial_status"] = Value::String("reliability_failure".to_string());
    reliability["hard_pass"] = Value::Null;
    reliability["task_points"] = Value::Null;
    let mut receipts = (0..3)
        .map(|index| receipt(index, index == 2))
        .collect::<Vec<_>>();
    receipts[0] = reliability;
    let cell = census_cell_from_input(
        "run-harness-raw".to_string(),
        CensusCellInput {
            receipts,
            trusted: Some(true),
            cell_status: Some("complete".to_string()),
            successes: Some(2),
            n: Some(3),
            point: Some(2.0 / 3.0),
            lower: Some(0.208),
            upper: Some(0.939),
            confidence: Some(0.95),
            method: Some("wilson".to_string()),
        },
    );
    assert!(!cell.eligible);
    assert_eq!(cell.task_scores[0].trial_status, "reliability_failure");
    assert!(cell
        .eligibility_reasons
        .iter()
        .any(|reason| reason == "task_fixture-0_not_terminal_quality_outcome"));
}

#[test]
fn census_comparison_serializes_target_fields_without_legacy_field() {
    let comparison = CensusComparison {
        schema_version: CENSUS_COMPARISON_SCHEMA,
        comparison_id: "comparison".to_string(),
        db: "db".to_string(),
        comparison_kind: "census_comparison",
        attribution: "config_delta",
        scope: "cross_harness",
        strictness: "exact_six_cell_controlled",
        shared_task_count: 3,
        interval: "descriptive",
        resolution: "underpowered",
        noise_floor_verdict: "underpowered",
        target_delta: 1.0,
        campaign_id: "campaign".to_string(),
        cohort_id: None,
        model_requested: None,
        effort_requested: None,
        provider_route_resolved: None,
        provider_effort_resolved: None,
        task_set_digest: None,
        task_set_size: None,
        stage_manifest_digest: None,
        cell_run_ids: Vec::new(),
        harness_comparisons: Vec::new(),
        expected_cell_count: 6,
        present_cell_count: 6,
        eligible_cell_count: 6,
        execution_complete: true,
        eligible: true,
        claim: None,
        note: "descriptive".to_string(),
        cells: Vec::new(),
    };
    let json = serde_json::to_value(comparison).expect("serialize census comparison");
    assert_eq!(json["target_delta"], 1.0);
    assert!(json.get("meets_target").is_none());
    assert!(json.get("resolvable_delta").is_none());
}

#[test]
fn census_bootstrap_interval_is_seed_robust_and_non_inferential() {
    let deltas = [-1.0, 0.0, 1.0];
    let seed = census_bootstrap_seed("harness");
    let interval = bootstrap_envelope(
        &deltas,
        |values: &[f64]| values.iter().sum::<f64>() / values.len() as f64,
        1_000,
        0.95,
        seed,
        32,
    )
    .expect("non-empty bootstrap envelope");
    assert_eq!(interval.seeds, 32);
    assert_eq!(interval.resamples, 1_000);
    assert!(interval.lower <= interval.point && interval.point <= interval.upper);
    assert_eq!(census_bootstrap_seed("harness"), seed);
    assert_ne!(census_bootstrap_seed("other-harness"), seed);
}
