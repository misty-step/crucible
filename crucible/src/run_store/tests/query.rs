use super::*;

#[test]
fn score_history_warns_on_response_model_drift_for_the_same_requested_slug() {
    let root = temp_dir("history-drift");
    let db = root.join("runs.sqlite");
    persist_report(
        &db,
        &prompt_report_with_response_model(&root, "test/model-a", 0, "provider/model-a-2024"),
    )
    .expect("persist first run");
    persist_report(
        &db,
        &prompt_report_with_response_model(&root, "test/model-a", 0, "provider/model-a-2025"),
    )
    .expect("persist second run");

    let history =
        score_history(&db, "prompt-smoke-v0", "test/model-a").expect("query score history");
    assert_eq!(history.points.len(), 2);
    let warning = history
        .response_model_drift_warning
        .expect("drift across two distinct response models must warn");
    assert!(warning.contains("test/model-a"), "{warning}");
    assert!(warning.contains("provider/model-a-2024"), "{warning}");
    assert!(warning.contains("provider/model-a-2025"), "{warning}");
}

#[test]
fn score_history_is_silent_when_response_models_agree() {
    let root = temp_dir("history-no-drift");
    let db = root.join("runs.sqlite");
    persist_report(
        &db,
        &prompt_report_with_response_model(&root, "test/model-a", 0, "provider/model-a-2024"),
    )
    .expect("persist first run");
    persist_report(
        &db,
        &prompt_report_with_response_model(&root, "test/model-a", 0, "provider/model-a-2024"),
    )
    .expect("persist second run");

    let history =
        score_history(&db, "prompt-smoke-v0", "test/model-a").expect("query score history");
    assert_eq!(history.points.len(), 2);
    assert!(
        history.response_model_drift_warning.is_none(),
        "identical response models across the history must not warn"
    );
}

#[test]
fn a_run_with_a_trace_artifact_is_inspectable_via_show_run_without_rereading_the_evidence() {
    // Backlog 030's CLI/MCP inspection path: `crucible runs show` (and
    // the MCP `crucible_runs_show` tool that calls the same
    // `show_run`) must point at a run's trace the same way it already
    // points at `evidence_path`/`spec_path` — no separate viewer, just
    // the artifact-pointer discipline the rest of the ledger uses.
    let root = temp_dir("judge-trace-persist");
    let db = root.join("runs.sqlite");
    let report = agentic_judge_report(&root, "test/judge-model", false);
    persist_report(&db, &report).expect("persist judge report with a trace artifact");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("agentic-judge-smoke"),
            ..Default::default()
        },
    )
    .expect("list runs");
    assert_eq!(list.runs.len(), 1);
    assert!(
        list.runs[0].trace_path.is_some(),
        "list_runs surfaces the recognized trace pointer"
    );

    let detail = show_run(&db, &list.runs[0].run_id).expect("show run");
    assert!(
        detail
            .artifacts
            .iter()
            .any(|artifact| artifact.kind == "trace"
                && artifact.path.ends_with("agentic-judge-trace.json")),
        "the trace artifact is listed with kind \"trace\": {:?}",
        detail.artifacts
    );
    assert!(
        detail.run.trace_path.is_some(),
        "the stored run row carries a trace_path pointer"
    );
    let run_record = detail
        .run_record
        .as_ref()
        .expect("run record is materialized");
    assert_eq!(
        run_record["trace_path"].as_str(),
        detail.run.trace_path.as_deref(),
        "the durable RunRecord's trace_path matches the queried row"
    );

    // Follow the pointer: the trace is a real, parseable
    // `crucible.trace.v1` artifact with the failed verdict inspectable
    // without re-running the judge call.
    let trace_path = detail.run.trace_path.expect("trace_path is present");
    let trace: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&trace_path).expect("read trace file"))
            .expect("trace file is valid JSON");
    assert_eq!(trace["schema_version"], "crucible.trace.v1");
    assert_eq!(trace["steps"][1]["outcome"], "fail");
}

#[test]
fn list_runs_respects_limit_and_offset() {
    let root = temp_dir("pagination");
    let db = root.join("runs.sqlite");

    // Five distinct runs under the same benchmark, persisted in order
    // model-0 .. model-4; created_at_unix_ms ties break on run_id DESC
    // (see the ORDER BY in list_runs), so seed a strictly increasing
    // ordinal into the config id via the model slug to make the expected
    // page order unambiguous without depending on wall-clock timing.
    for i in 0..5 {
        let report = prompt_report(&root, &format!("model-{i}"), true);
        persist_report(&db, &report).expect("persist report");
    }

    let unpaged = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list all runs");
    assert_eq!(
            unpaged.runs.len(),
            5,
            "no limit set means every matching row still comes back, unchanged from before pagination existed"
        );

    let page_one = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            limit: Some(2),
            offset: Some(0),
            ..Default::default()
        },
    )
    .expect("list first page");
    assert_eq!(page_one.runs.len(), 2, "limit=2 returns exactly 2 rows");

    let page_two = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            limit: Some(2),
            offset: Some(2),
            ..Default::default()
        },
    )
    .expect("list second page");
    assert_eq!(
        page_two.runs.len(),
        2,
        "offset=2, limit=2 returns the next 2 rows"
    );
    assert_ne!(
        page_one.runs[0].run_id, page_two.runs[0].run_id,
        "the second page does not repeat the first page's rows"
    );
    assert_ne!(
        page_one.runs[1].run_id, page_two.runs[0].run_id,
        "the second page does not repeat the first page's rows"
    );

    let page_three = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            limit: Some(2),
            offset: Some(4),
            ..Default::default()
        },
    )
    .expect("list third (partial) page");
    assert_eq!(
        page_three.runs.len(),
        1,
        "the last page only has the one remaining row"
    );

    let page_four = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            limit: Some(2),
            offset: Some(6),
            ..Default::default()
        },
    )
    .expect("list past the end");
    assert!(
        page_four.runs.is_empty(),
        "an offset past the last row returns no rows, not an error"
    );

    // Every row across the pages accounts for all 5 without duplicates.
    let mut paged_ids: Vec<&str> = page_one
        .runs
        .iter()
        .chain(page_two.runs.iter())
        .chain(page_three.runs.iter())
        .map(|run| run.run_id.as_str())
        .collect();
    paged_ids.sort_unstable();
    let mut unpaged_ids: Vec<&str> = unpaged.runs.iter().map(|run| run.run_id.as_str()).collect();
    unpaged_ids.sort_unstable();
    assert_eq!(
        paged_ids, unpaged_ids,
        "paging through with limit=2 covers exactly the same rows as the unpaged list"
    );
}

#[test]
fn parse_timestamp_bound_accepts_rfc3339_and_bare_date() {
    let rfc3339 = parse_timestamp_bound("2026-07-01T00:00:00Z").expect("RFC3339 parses");
    let bare_date = parse_timestamp_bound("2026-07-01").expect("bare date parses");
    assert_eq!(
        rfc3339, bare_date,
        "a bare date is UTC midnight of the same instant as the equivalent RFC3339 timestamp"
    );

    let midday = parse_timestamp_bound("2026-07-01T12:30:00Z").expect("RFC3339 with a time parses");
    assert!(
        midday > rfc3339,
        "a later time of day on the same date parses to a later Unix ms value"
    );
}

#[test]
fn persisted_timestamp_formatter_emits_exact_milliseconds() {
    let fractional = OffsetDateTime::parse("2026-08-10T19:04:24.123456789Z", &Rfc3339).unwrap();
    let whole_second = OffsetDateTime::parse("2026-08-10T19:04:24Z", &Rfc3339).unwrap();

    assert_eq!(rfc3339_millis(fractional), "2026-08-10T19:04:24.123Z");
    assert_eq!(rfc3339_millis(whole_second), "2026-08-10T19:04:24.000Z");
}

#[test]
fn parse_timestamp_bound_rejects_an_empty_string() {
    let err = parse_timestamp_bound("").expect_err("an empty string is not a timestamp");
    let message = err.to_string();
    assert!(
        message.contains("invalid timestamp") && message.contains("\"\""),
        "error names the empty value and the field's expected shape: {message}"
    );
}

#[test]
fn parse_timestamp_bound_rejects_garbage() {
    let err = parse_timestamp_bound("not-a-date").expect_err("garbage input is not a timestamp");
    let message = err.to_string();
    assert!(
        message.contains("not-a-date") && message.contains("RFC3339"),
        "error names the offending value and the accepted formats: {message}"
    );
}

#[test]
fn persists_harness_and_tool_allowlist_when_evidence_declares_them() {
    let root = temp_dir("harness-persist");
    let db = root.join("runs.sqlite");
    let report = prompt_report(&root, "test/model-a", true);
    set_harness_and_tools(&report, "claude-code", &["bash", "web_search"]);
    persist_report(&db, &report).expect("persist report with harness/tool_allowlist");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list runs");
    assert_eq!(list.runs.len(), 1);
    let run = &list.runs[0];
    assert_eq!(run.harness.as_deref(), Some("claude-code"));
    assert_eq!(
        run.tool_allowlist,
        vec!["bash".to_string(), "web_search".to_string()]
    );
    assert!(
        run.config_id.contains("harness=claude-code"),
        "config identity encodes the recorded harness: {}",
        run.config_id
    );
    assert!(
        run.config_id.contains("tools="),
        "config identity encodes the recorded tool allowlist: {}",
        run.config_id
    );

    // show_run reads the same columns back, independent of list_runs.
    let detail = show_run(&db, &run.run_id).expect("show run");
    assert_eq!(detail.run.harness.as_deref(), Some("claude-code"));
    assert_eq!(
        detail.run.tool_allowlist,
        vec!["bash".to_string(), "web_search".to_string()]
    );
}

#[test]
fn run_list_filter_matches_by_harness() {
    let root = temp_dir("harness-filter");
    let db = root.join("runs.sqlite");
    let claude = prompt_report(&root, "test/model-a", true);
    set_harness_and_tools(&claude, "claude-code", &["bash"]);
    persist_report(&db, &claude).expect("persist claude-code run");

    let codex = prompt_report(&root, "test/model-b", true);
    set_harness_and_tools(&codex, "codex", &["apply_patch"]);
    persist_report(&db, &codex).expect("persist codex run");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            harness: Some("codex"),
            ..Default::default()
        },
    )
    .expect("list runs filtered by harness");
    assert_eq!(list.runs.len(), 1);
    assert_eq!(list.runs[0].model.as_deref(), Some("test/model-b"));
    assert_eq!(list.runs[0].harness.as_deref(), Some("codex"));
}

#[test]
fn score_history_orders_points_oldest_first_for_one_config() {
    let root = temp_dir("history");
    let db = root.join("runs.sqlite");
    persist_report(&db, &prompt_report(&root, "test/model-a", false)).expect("persist run 1");
    persist_report(&db, &prompt_report(&root, "test/model-a", true)).expect("persist run 2");
    persist_report(&db, &prompt_report(&root, "test/model-a", true)).expect("persist run 3");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list runs to fix up timestamps");
    assert_eq!(list.runs.len(), 3);
    // Assign deterministic, deliberately-scrambled timestamps so the test
    // proves score_history sorts rather than happening to already be in
    // insertion order.
    let run_ids: Vec<&str> = list.runs.iter().map(|run| run.run_id.as_str()).collect();
    set_created_at(&db, run_ids[0], 3_000);
    set_created_at(&db, run_ids[1], 1_000);
    set_created_at(&db, run_ids[2], 2_000);

    let history = score_history(&db, "prompt-smoke-v0", "test/model-a").expect("score history");
    assert_eq!(history.benchmark, "prompt-smoke-v0");
    assert_eq!(history.config_query, "test/model-a");
    assert_eq!(history.points.len(), 3);
    assert_eq!(
        history
            .points
            .iter()
            .map(|p| p.created_at_unix_ms)
            .collect::<Vec<_>>(),
        vec![1_000, 2_000, 3_000],
        "points are ordered oldest to newest, not insertion order"
    );
    assert_eq!(history.points[0].run_id, run_ids[1]);
    assert_eq!(history.points[1].run_id, run_ids[2]);
    assert_eq!(history.points[2].run_id, run_ids[0]);
}

#[test]
fn score_history_matches_a_bare_model_slug_like_compare_configs_does() {
    let root = temp_dir("history-model-slug");
    let db = root.join("runs.sqlite");
    persist_report(&db, &prompt_report(&root, "test/model-a", true)).expect("persist run");

    // No richer config_id namespace was ever declared for this evidence,
    // so the config/model either-match rule (shared with compare_configs)
    // must let a bare model slug find the run.
    let history = score_history(&db, "prompt-smoke-v0", "test/model-a").expect("history");
    assert_eq!(history.points.len(), 1);
}

#[test]
fn score_history_is_empty_for_an_unknown_config() {
    let root = temp_dir("history-empty");
    let db = root.join("runs.sqlite");
    persist_report(&db, &prompt_report(&root, "test/model-a", true)).expect("persist run");

    let history = score_history(&db, "prompt-smoke-v0", "test/model-nonexistent").expect("history");
    assert!(history.points.is_empty());
}

#[test]
fn pivot_by_model_keeps_only_the_latest_run_per_model() {
    let root = temp_dir("pivot");
    let db = root.join("runs.sqlite");
    persist_report(&db, &prompt_report(&root, "test/model-a", false))
        .expect("persist model-a run 1 (older, failing)");
    persist_report(&db, &prompt_report(&root, "test/model-a", true))
        .expect("persist model-a run 2 (newer, passing)");
    persist_report(&db, &prompt_report(&root, "test/model-b", true)).expect("persist model-b run");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            model: Some("test/model-a"),
            ..Default::default()
        },
    )
    .expect("list model-a runs to fix up timestamps");
    assert_eq!(list.runs.len(), 2);
    // list_runs orders DESC, so [0] is whichever was inserted last; force
    // an explicit, unambiguous ordering regardless of real-clock timing.
    let (older_run_id, newer_run_id) = (list.runs[1].run_id.clone(), list.runs[0].run_id.clone());
    set_created_at(&db, &older_run_id, 1_000);
    set_created_at(&db, &newer_run_id, 2_000);

    let pivot = pivot_by_model(&db, "prompt-smoke-v0", None).expect("pivot across every harness");
    assert_eq!(pivot.benchmark, "prompt-smoke-v0");
    assert!(pivot.harness.is_none());
    assert_eq!(
        pivot.rows.len(),
        2,
        "one row per distinct model: {:?}",
        pivot.rows.iter().map(|r| &r.model).collect::<Vec<_>>()
    );
    let by_model: HashMap<&str, &PivotRow> = pivot
        .rows
        .iter()
        .map(|row| (row.model.as_deref().unwrap(), row))
        .collect();
    assert_eq!(by_model["test/model-a"].latest_run.run_id, newer_run_id);
    assert_eq!(
        by_model["test/model-b"].latest_run.model.as_deref(),
        Some("test/model-b")
    );
}

#[test]
fn pivot_by_model_narrows_to_one_harness_when_given() {
    let root = temp_dir("pivot-harness");
    let db = root.join("runs.sqlite");
    let claude = prompt_report(&root, "test/model-a", true);
    set_harness_and_tools(&claude, "claude-code", &["bash"]);
    persist_report(&db, &claude).expect("persist claude-code run");

    let codex = prompt_report(&root, "test/model-b", true);
    set_harness_and_tools(&codex, "codex", &["apply_patch"]);
    persist_report(&db, &codex).expect("persist codex run");

    let pivot =
        pivot_by_model(&db, "prompt-smoke-v0", Some("codex")).expect("pivot narrowed to codex");
    assert_eq!(pivot.harness.as_deref(), Some("codex"));
    assert_eq!(pivot.rows.len(), 1);
    assert_eq!(pivot.rows[0].model.as_deref(), Some("test/model-b"));
    assert_eq!(pivot.rows[0].latest_run.harness.as_deref(), Some("codex"));
}
