use super::*;
use crate::eval_run::{Score, RUN_REPORT_SCHEMA};

mod census;
mod comparison;
mod harbor;
mod identity;
mod judge;
mod migrations;
mod persistence;
mod provenance;
mod query;
mod runner_exchange;

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("crucible-run-store-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// ---- factory-fleet ff-s1: CRUCIBLE_DB central-ledger env -----------
//
// `default_db_path` reads process-global env, and `cargo test` runs this
// crate's tests in parallel within one process (same concern `canary.rs`'s
// own `ENV_LOCK` documents) -- serialize every test that touches
// `CRUCIBLE_DB` on this lock so no other thread ever observes a torn env
// mid-test.
static CRUCIBLE_DB_ENV_LOCK: Mutex<()> = Mutex::new(());

// ---- factory-fleet ff-s1: run provenance (git_sha/repo) -------------

// ---- factory-fleet ff-s1: additive migration for git_sha/repo -------

fn seed_response_model_legacy_db(db: &Path, extra_column: bool) {
    let conn = Connection::open(db).expect("open legacy ledger");
    conn.execute_batch(
        "CREATE TABLE invocations (
                invocation_id TEXT PRIMARY KEY,
                created_at_unix_ms INTEGER NOT NULL,
                output_dir TEXT NOT NULL,
                run_report_path TEXT NOT NULL,
                report_schema_version TEXT NOT NULL,
                report_json TEXT NOT NULL
            );
            CREATE TABLE run_records (
                run_id TEXT PRIMARY KEY,
                invocation_id TEXT NOT NULL REFERENCES invocations(invocation_id) ON DELETE CASCADE,
                ordinal INTEGER NOT NULL,
                benchmark_id TEXT NOT NULL,
                title TEXT NOT NULL,
                runner_kind TEXT NOT NULL,
                config_id TEXT NOT NULL,
                provider TEXT,
                model TEXT,
                created_at_unix_ms INTEGER NOT NULL,
                output_dir TEXT NOT NULL,
                run_report_path TEXT NOT NULL,
                evidence_path TEXT,
                spec_path TEXT,
                score_metric TEXT NOT NULL,
                successes INTEGER NOT NULL,
                n INTEGER NOT NULL,
                point REAL,
                lower REAL NOT NULL,
                upper REAL NOT NULL,
                confidence REAL NOT NULL,
                score_method TEXT NOT NULL,
                eval_json TEXT NOT NULL,
                harness TEXT,
                tool_allowlist TEXT,
                trace_path TEXT,
                trusted INTEGER NOT NULL DEFAULT 1,
                response_model TEXT NOT NULL DEFAULT '',
                scoring_id TEXT NOT NULL DEFAULT '',
                resource_envelope TEXT,
                git_sha TEXT,
                repo TEXT
            );
            CREATE TABLE run_record_audit (run_id TEXT NOT NULL);
            CREATE INDEX explicit_run_records_benchmark ON run_records(benchmark_id);
            CREATE TRIGGER explicit_run_records_audit
            AFTER UPDATE OF response_model ON run_records
            BEGIN
                INSERT INTO run_record_audit(run_id) VALUES (NEW.run_id);
            END;",
    )
    .expect("create legacy response-model schema");
    if extra_column {
        conn.execute("ALTER TABLE run_records ADD COLUMN legacy_extra TEXT", [])
            .expect("add unrecognized legacy column");
    }
    conn.execute(
        "INSERT INTO invocations (
                invocation_id, created_at_unix_ms, output_dir, run_report_path,
                report_schema_version, report_json
            ) VALUES ('inv-legacy', 1, 'out', 'out/report.json', 'report.v1', '{}')",
        [],
    )
    .expect("seed legacy invocation");
    conn.execute(
            "INSERT INTO run_records (
                run_id, invocation_id, ordinal, benchmark_id, title, runner_kind,
                config_id, provider, model, created_at_unix_ms, output_dir,
                run_report_path, evidence_path, spec_path, score_metric, successes,
                n, point, lower, upper, confidence, score_method, eval_json,
                harness, tool_allowlist, trace_path, trusted, response_model,
                scoring_id, resource_envelope, git_sha, repo
            ) VALUES
                ('run-legacy', 'inv-legacy', 0, 'legacy-bench', 'Legacy', 'key_recall',
                 'legacy-config', NULL, NULL, 1, 'out', 'out/report.json', NULL, NULL,
                 'pr_review_key_recall', 1, 1, 1.0, 0.0, 1.0, 0.95, 'wilson', '{}',
                 NULL, NULL, NULL, 1, '', '', NULL, NULL, NULL),
                ('run-legacy-preserved', 'inv-legacy', 1, 'legacy-bench', 'Legacy preserved', 'key_recall',
                 'legacy-config', NULL, NULL, 2, 'out', 'out/report.json', NULL, NULL,
                 'pr_review_key_recall', 1, 1, 1.0, 0.0, 1.0, 0.95, 'wilson', '{}',
                 NULL, NULL, NULL, 1, 'provider/model', '', NULL, NULL, NULL)",
            [],
        )
        .expect("seed legacy run rows");
}

fn identity_receipt() -> CanonicalTaskReceipt {
    serde_json::from_str(r#"{
            "schema_version": "harness_census.trial_receipt.v1",
            "crucible_run_id": "identity-run",
            "cell_id": "identity-cell",
            "cell_run_id": "identity-campaign--identity-cell",
            "cell_kind": "controlled",
            "campaign_id": "identity-campaign",
            "stage_manifest_digest": "sha256:stage",
            "trial_id": "identity-trial",
            "source_cluster": "cluster",
            "task_id": "identity-task",
            "dockerfile_digest": "sha256:dockerfile",
            "gateway_digest": "sha256:gateway",
            "gateway_dockerfile_digest": "sha256:gateway-dockerfile",
            "compose_digest": "sha256:compose",
            "task_digest": "sha256:task",
            "comparison_task_digest": "sha256:comparison-task",
            "task_set_digest": "sha256:task-set",
            "task_set_size": 1,
            "retry_policy_digest": "sha256:retry",
            "agent_kwargs_base_digest": "sha256:kwargs-base",
            "profile_digest": "sha256:profile",
            "grader_digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "effort_requested": "low",
            "agent_kwargs_digest": "sha256:kwargs-a",
            "agent_allowed_hosts_digest": "sha256:hosts-a",
            "harness": "omp",
            "harness_version": "17.2.11",
            "composition": "compose-a",
            "composition_digest": "sha256:composition",
            "adapter_digest": "sha256:adapter",
            "context_digest": "sha256:context",
            "context_manifest_digest": "sha256:6666666666666666666666666666666666666666666666666666666666666666",
            "context_pack_digest": "sha256:7777777777777777777777777777777777777777777777777777777777777777",
            "skill_digest": "sha256:skill",
            "mcp_digest": "sha256:mcp",
            "tool_manifest_digest": "sha256:tools",
            "network_mode": "public",
            "transport_network_mode": "allowlist",
            "network_enforcement": "docker_internal_mint_gateway",
            "task_network_enforcement": "docker_internal_network",
            "trial_status": "success",
            "transport_retry_count": 0
        }"#)
        .expect("build identity receipt")
}

// ---- resolve_power / PowerResolution -------------------------------
//
// Kotawala's resolution diagnostic (arXiv:2605.30315) beside a paired
// McNemar comparison. Reference (b, c, n) cases below are pinned against
// hand-verified McNemar p-values and `required_n_paired` outputs (see
// `crucible-core/src/measure/power.rs` for the underlying formula's own
// pinned tests) — this module only checks that `resolve_power` wires
// them together correctly and produces the right `diagnosis` label.

fn mcnemar_outcome(b: u64, c: u64, alpha: f64) -> McnemarOutcome {
    let cmp = PairedComparison::mcnemar(b, c);
    McnemarOutcome {
        b: cmp.b,
        c: cmp.c,
        statistic: cmp.statistic,
        p_value: cmp.p_value,
        verdict: cmp.verdict(alpha),
    }
}

fn write_prompt_spec(path: &Path, system_prompt: &str) {
    std::fs::write(
        path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema_version": "crucible.eval_spec.v1",
            "id": "prompt-smoke-v0",
            "task": "prompt smoke",
            "inputs": "one prompt",
            "outputs": "text",
            "graders": {"graders": [{"id": "text", "kind": "deterministic"}]},
            "aggregation": "proportion",
            "uncertainty": {"method": "wilson", "confidence": 0.95},
            "decision": "test prompt execution",
            "runner": {
                "kind": "prompt_benchmark",
                "corpus": {
                    "source": "prompt_benchmark",
                    "config": {
                        "provider": "open_router",
                        "model": "treated",
                        "system_prompt": system_prompt,
                        "credential_env": "OPENROUTER_API_KEY"
                    },
                    "tasks": [{
                        "task_id": "exact",
                        "prompt": "reply crucible-smoke",
                        "expectation": {"kind": "exact", "value": "crucible-smoke"}
                    }]
                }
            }
        }))
        .expect("serialize prompt spec"),
    )
    .expect("write spec artifact");
}

fn prompt_report(root: &Path, model: &str, success: bool) -> RunReport {
    prompt_report_with_temperature(root, model, success, Some(0))
}

fn prompt_report_with_temperature(
    root: &Path,
    model: &str,
    success: bool,
    temperature: Option<u32>,
) -> RunReport {
    let out = root.join(model.replace('/', "-"));
    std::fs::create_dir_all(&out).expect("create output dir");
    write_prompt_spec(&root.join("prompt-smoke-v0.json"), "prompt-one");
    let mut prompt_evidence = serde_json::json!({
        "schema_version": "crucible.prompt_run_evidence.v1",
        "spec_id": "prompt-smoke-v0",
        "spec": root.join("prompt-smoke-v0.json").display().to_string(),
        "runner": "prompt_benchmark",
        "provider": "open_router",
        "model": model,
        "system_prompt_hash": "fnv1a64:test",
        "max_output_units": 8,
        "score": {
            "metric": "prompt_rubric_pass_rate",
            "successes": if success { 1 } else { 0 },
            "n": 1,
            "point": if success { 1.0 } else { 0.0 },
            "lower": 0.0,
            "upper": 1.0,
            "confidence": 0.95,
            "method": "Wilson"
        },
        "totals": {
            "tasks": 1,
            "passed": if success { 1 } else { 0 },
            "failed": if success { 0 } else { 1 }
        },
        "tasks": [{
            "task_id": "exact",
            "class": "format_adherence",
            "prompt_hash": "fnv1a64:prompt",
            "rubric_hash": "fnv1a64:rubric",
            "passed": success,
            "output": if success { "crucible-smoke" } else { "miss" },
            "latency_ms": 42,
            "response_id": "fake-response",
            "requested_model": model,
            "response_model": model,
            "prompt_tokens": 7,
            "completion_tokens": 3,
            "total_tokens": 10,
            "cost_usd": 0.0
        }]
    });
    if let Some(temperature) = temperature {
        prompt_evidence["temperature"] = serde_json::json!(temperature);
    }
    let evidence_path = out.join("prompt-run.json");
    std::fs::write(
        &evidence_path,
        format!(
            "{}\n",
            serde_json::to_string_pretty(&prompt_evidence).unwrap()
        ),
    )
    .expect("write prompt evidence");

    RunReport {
        schema_version: RUN_REPORT_SCHEMA,
        output_dir: out.display().to_string(),
        evals: vec![EvalReport {
            id: "prompt-smoke-v0".to_string(),
            title: "Prompt smoke".to_string(),
            score: Score {
                metric: "prompt_rubric_pass_rate",
                successes: if success { 1 } else { 0 },
                n: 1,
                point: Some(if success { 1.0 } else { 0.0 }),
                lower: 0.0,
                upper: 1.0,
                confidence: 0.95,
                method: "Wilson",
            },
            pass_at_k: None,
            artifacts: vec![
                root.join("prompt-smoke-v0.json").display().to_string(),
                evidence_path.display().to_string(),
            ],
            notes: Vec::new(),
        }],
    }
}

fn pass_k_report(
    root: &Path,
    candidate_id: &str,
    arena_version: &str,
    composition_hash: &str,
    k: u64,
    passed: bool,
) -> RunReport {
    let out = root.join(format!("pass-k-{}-{k}", candidate_id.replace('/', "-")));
    std::fs::create_dir_all(&out).expect("create pass^k output dir");
    let spec_path = root.join("key-recall-v0.json");
    std::fs::write(
        &spec_path,
        r#"{"schema_version":"crucible.eval_spec.v1","task":"key-recall"}"#,
    )
    .expect("write pass^k spec artifact");
    let tasks: Vec<Value> = (0..k)
        .map(|trial| {
            serde_json::json!({
                "task_id": "shared-task",
                "run_id": format!("{candidate_id}-{trial}"),
                "trial": trial,
                "candidate_id": candidate_id,
                "candidate_kind": "mutable-label",
                "arena_id": "review-arena",
                "arena_version": arena_version,
                "composition_hash": composition_hash,
                "missed": if passed { 0 } else { 1 },
                "false_positives": 0,
                "dropped_invalid": 0,
                "error": null,
                "scorer_error": null
            })
        })
        .collect();
    let evidence = serde_json::json!({
        "schema_version": "crucible.spec_run_evidence.v1",
        "spec_id": "key-recall-v0",
        "spec": spec_path.display().to_string(),
        "runner": "key_recall",
        "corpus": {
            "source": "daedalus_trials",
            "arena_id": "review-arena",
            "arena_version": arena_version,
            "composition_hash": composition_hash,
            "candidate_id": candidate_id
        },
        "score": {
            "metric": "pr_review_key_recall",
            "successes": if passed { 1 } else { 0 },
            "n": 1,
            "point": if passed { 1.0 } else { 0.0 },
            "lower": 0.0,
            "upper": 1.0,
            "confidence": 0.95,
            "method": "Wilson"
        },
        "tasks": tasks,
        "pass_k": {
            "k": k,
            "score": {
                "metric": "pass_k_task_consistency",
                "successes": if passed { 1 } else { 0 },
                "n": 1,
                "point": if passed { 1.0 } else { 0.0 },
                "lower": 0.0,
                "upper": 1.0,
                "confidence": 0.95,
                "method": "Wilson"
            }
        }
    });
    let evidence_path = out.join("task-results.json");
    std::fs::write(
        &evidence_path,
        format!("{}\n", serde_json::to_string_pretty(&evidence).unwrap()),
    )
    .expect("write pass^k evidence");

    RunReport {
        schema_version: RUN_REPORT_SCHEMA,
        output_dir: out.display().to_string(),
        evals: vec![EvalReport {
            id: "key-recall-v0".to_string(),
            title: "Key recall".to_string(),
            score: Score {
                metric: "pr_review_key_recall",
                successes: if passed { 1 } else { 0 },
                n: 1,
                point: Some(if passed { 1.0 } else { 0.0 }),
                lower: 0.0,
                upper: 1.0,
                confidence: 0.95,
                method: "Wilson",
            },
            pass_at_k: None,
            artifacts: vec![
                spec_path.display().to_string(),
                evidence_path.display().to_string(),
            ],
            notes: Vec::new(),
        }],
    }
}

fn set_system_prompt_hash(report: &RunReport, hash: &str) {
    let evidence_path = Path::new(&report.evals[0].artifacts[1]);
    let mut evidence: Value = serde_json::from_str(
        &std::fs::read_to_string(evidence_path).expect("read prompt evidence"),
    )
    .expect("parse prompt evidence");
    evidence["system_prompt_hash"] = serde_json::json!(hash);
    std::fs::write(
        evidence_path,
        serde_json::to_string_pretty(&evidence).unwrap(),
    )
    .expect("rewrite prompt evidence");
}

fn add_tracked_result(report: &RunReport, check_id: &str, passed: bool) {
    let evidence_path = Path::new(&report.evals[0].artifacts[1]);
    let mut evidence: Value = serde_json::from_str(
        &std::fs::read_to_string(evidence_path).expect("read prompt evidence"),
    )
    .expect("prompt evidence is JSON");
    evidence["tasks"][0]["tracked_results"] =
        serde_json::json!([{ "id": check_id, "passed": passed }]);
    std::fs::write(
        evidence_path,
        format!("{}\n", serde_json::to_string_pretty(&evidence).unwrap()),
    )
    .expect("rewrite prompt evidence with tracked results");
}

/// Fabricated `crucible.harbor_run_evidence.v1` evidence — no real
/// `harbor`/Docker subprocess involved, matching this file's existing
/// prompt/judge fixture style (persistence and pairing are tested against
/// the evidence shape, not against a live Harbor run; that's covered by
/// the crucible-034 receipt's separate live smoke transcript).
fn harbor_report(root: &Path, agent: &str, task_id: &str, passed: bool) -> RunReport {
    let out = root.join(format!("harbor-{agent}-{task_id}"));
    std::fs::create_dir_all(&out).expect("create output dir");
    std::fs::write(
        root.join("harbor-smoke-v0.json"),
        r#"{"schema_version":"crucible.eval_spec.v1","task":"harbor-smoke"}"#,
    )
    .expect("write spec artifact");
    let reward = if passed { 1.0 } else { 0.0 };
    let harbor_evidence = serde_json::json!({
        "schema_version": "crucible.harbor_run_evidence.v1",
        "spec_id": "harbor-smoke-v0",
        "spec": root.join("harbor-smoke-v0.json").display().to_string(),
        "runner": "harbor_task",
        "agent": agent,
        "score": {
            "metric": "harbor_reward_pass_rate",
            "successes": if passed { 1 } else { 0 },
            "n": 1,
            "point": if passed { 1.0 } else { 0.0 },
            "lower": 0.0,
            "upper": 1.0,
            "confidence": 0.95,
            "method": "Wilson"
        },
        "totals": {
            "tasks": 1,
            "passed": if passed { 1 } else { 0 },
            "failed": if passed { 0 } else { 1 }
        },
        "tasks": [{
            "task_id": task_id,
            "task_dir": "/tmp/does-not-matter",
            "agent": agent,
            "harbor_task_ref": format!("misty-step/{task_id}"),
            "passed": passed,
            "reward": reward,
            "reward_breakdown": {"reward": reward},
            "latency_ms": 13000,
            "verifier_summary": if passed { "1" } else { "0" },
            "evidence_json": {"task_name": format!("misty-step/{task_id}")}
        }]
    });
    let evidence_path = out.join("harbor-run.json");
    std::fs::write(
        &evidence_path,
        format!(
            "{}\n",
            serde_json::to_string_pretty(&harbor_evidence).unwrap()
        ),
    )
    .expect("write harbor evidence");

    RunReport {
        schema_version: RUN_REPORT_SCHEMA,
        output_dir: out.display().to_string(),
        evals: vec![EvalReport {
            id: "harbor-smoke-v0".to_string(),
            title: "Harbor smoke".to_string(),
            score: Score {
                metric: "harbor_reward_pass_rate",
                successes: if passed { 1 } else { 0 },
                n: 1,
                point: Some(if passed { 1.0 } else { 0.0 }),
                lower: 0.0,
                upper: 1.0,
                confidence: 0.95,
                method: "Wilson",
            },
            pass_at_k: None,
            artifacts: vec![
                root.join("harbor-smoke-v0.json").display().to_string(),
                evidence_path.display().to_string(),
            ],
            notes: Vec::new(),
        }],
    }
}

fn add_harbor_reliability_task(report: &RunReport, task_id: &str) {
    let evidence_path = Path::new(&report.evals[0].artifacts[1]);
    let mut evidence: Value =
        serde_json::from_str(&std::fs::read_to_string(evidence_path).unwrap()).unwrap();
    let agent = evidence["agent"].clone();
    evidence["reliability_failures"] = serde_json::json!(1);
    evidence["tasks"]
        .as_array_mut()
        .expect("Harbor tasks")
        .push(serde_json::json!({
            "task_id": task_id,
            "task_dir": "/tmp/does-not-matter",
            "agent": agent,
            "harbor_task_ref": format!("misty-step/{task_id}"),
            "passed": null,
            "reward": null,
            "reward_breakdown": null,
            "reliability_failure": {
                "code": "provider_rate_limited",
                "retryable": true
            },
            "latency_ms": 1000,
            "evidence_json": {"exception_info": {"exception_type": "RateLimitError"}}
        }));
    std::fs::write(evidence_path, serde_json::to_vec_pretty(&evidence).unwrap())
        .expect("write Harbor reliability fixture");
}

/// Rewrite a persisted-and-reloadable harbor evidence fixture's
/// `resource_envelope` -- `None` explicitly clears any key rather than
/// leaving it absent (harbor_report never writes one), so callers can
/// build both "declared" and "declared absent" fixtures from one helper.
fn harbor_report_with_envelope(
    root: &Path,
    agent: &str,
    task_id: &str,
    passed: bool,
    envelope: Option<serde_json::Value>,
) -> RunReport {
    let report = harbor_report(root, agent, task_id, passed);
    let evidence_path = Path::new(&report.evals[0].artifacts[1]).to_path_buf();
    let mut evidence: Value =
        serde_json::from_str(&std::fs::read_to_string(&evidence_path).unwrap()).unwrap();
    match envelope {
        Some(envelope) => evidence["resource_envelope"] = envelope,
        None => {
            if let Some(obj) = evidence.as_object_mut() {
                obj.remove("resource_envelope");
            }
        }
    }
    std::fs::write(
        &evidence_path,
        serde_json::to_string_pretty(&evidence).unwrap(),
    )
    .expect("rewrite harbor evidence with a resource_envelope override");
    report
}

fn agentic_judge_report(root: &Path, model: &str, verdict: bool) -> RunReport {
    let out = root.join(format!("judge-{}", model.replace('/', "-")));
    std::fs::create_dir_all(&out).expect("create output dir");
    std::fs::write(
        root.join("agentic-judge-smoke.json"),
        r#"{"schema_version":"crucible.eval_spec.v1","task":"agentic-judge-smoke"}"#,
    )
    .expect("write spec artifact");
    let judge_evidence = serde_json::json!({
        "schema_version": "crucible.agentic_judge_evidence.v1",
        "spec_id": "agentic-judge-smoke",
        "spec": root.join("agentic-judge-smoke.json").display().to_string(),
        "runner": "agentic_judge",
        "provider": "open_router",
        "model": model,
        "temperature": 0,
        "system_prompt_hash": "fnv1a64:judge-protocol",
        "score": {
            "metric": "judge_pass_rate",
            "successes": if verdict { 1 } else { 0 },
            "n": 1,
            "point": if verdict { 1.0 } else { 0.0 },
            "lower": 0.0,
            "upper": 1.0,
            "confidence": 0.95,
            "method": "Wilson"
        },
        "totals": {
            "tasks": 1,
            "passed": if verdict { 1 } else { 0 },
            "failed": if verdict { 0 } else { 1 }
        },
        "tasks": [{
            "task_id": "real-1",
            "prompt_hash": "fnv1a64:judge-prompt",
            "rubric_hash": "fnv1a64:judge-rubric",
            "expected_pass": serde_json::Value::Null,
            "passed": verdict,
            "output": if verdict { "VERDICT: PASS\ngood" } else { "VERDICT: FAIL\nbad" },
            "latency_ms": 42,
            "response_id": "fake-judge-response",
            "requested_model": model,
            "response_model": model,
            "prompt_tokens": 7,
            "completion_tokens": 3,
            "total_tokens": 10,
            "cost_usd": 0.0
        }]
    });
    let evidence_path = out.join("agentic-judge-run.json");
    std::fs::write(
        &evidence_path,
        format!(
            "{}\n",
            serde_json::to_string_pretty(&judge_evidence).unwrap()
        ),
    )
    .expect("write agentic judge evidence");

    // The trace artifact `run_agentic_judge_with_client` writes alongside
    // its evidence (backlog 030) — enough here to prove the run-store
    // recognizes and points to it, not a full step-by-step fixture.
    let trace = serde_json::json!({
        "schema_version": "crucible.trace.v1",
        "subject_id": "agentic-judge-smoke",
        "steps": [{
            "sequence": 0,
            "kind": "judge_call",
            "label": "real-1",
            "detail": {"model": model},
        }, {
            "sequence": 1,
            "kind": "verdict_parsed",
            "label": "real-1",
            "detail": {"raw_output": if verdict { "VERDICT: PASS\ngood" } else { "VERDICT: FAIL\nbad" }},
            "outcome": if verdict { "pass" } else { "fail" },
        }],
    });
    let trace_path = out.join("agentic-judge-trace.json");
    std::fs::write(
        &trace_path,
        format!("{}\n", serde_json::to_string_pretty(&trace).unwrap()),
    )
    .expect("write agentic judge trace");

    RunReport {
        schema_version: RUN_REPORT_SCHEMA,
        output_dir: out.display().to_string(),
        evals: vec![EvalReport {
            id: "agentic-judge-smoke".to_string(),
            title: "Agentic judge smoke".to_string(),
            score: Score {
                metric: "judge_pass_rate",
                successes: if verdict { 1 } else { 0 },
                n: 1,
                point: Some(if verdict { 1.0 } else { 0.0 }),
                lower: 0.0,
                upper: 1.0,
                confidence: 0.95,
                method: "Wilson",
            },
            pass_at_k: None,
            artifacts: vec![
                root.join("agentic-judge-smoke.json").display().to_string(),
                evidence_path.display().to_string(),
                trace_path.display().to_string(),
            ],
            notes: Vec::new(),
        }],
    }
}

/// Like [`agentic_judge_report`] but with a `calibration` object attached
/// to the judge evidence — the shape `run_agentic_judge_with_client`
/// writes when the run declared calibration tasks (backlog 029).
fn agentic_judge_report_with_calibration(
    root: &Path,
    model: &str,
    licence_key: &str,
    unlocked: bool,
) -> RunReport {
    let report = agentic_judge_report(root, model, true);
    let evidence_path = Path::new(&report.evals[0].artifacts[1]).to_path_buf();
    let mut evidence: Value =
        serde_json::from_str(&std::fs::read_to_string(&evidence_path).unwrap()).unwrap();
    evidence["calibration"] = serde_json::json!({
        "schema_version": "crucible.calibration_record.v1",
        "judge_id": model,
        "n": 5,
        "agreement": if unlocked { 0.9 } else { 0.4 },
        "cohen_kappa": if unlocked { 0.8 } else { 0.1 },
        "confusion": {
            "true_positive": 4, "false_positive": 1, "false_negative": 0, "true_negative": 0
        },
        "false_positive_rate": 1.0,
        "false_negative_rate": 0.0,
        "unknown_count": 0,
        "generator_id": "test/generator",
        "self_evaluation_bias_risk": false,
        "unlock_threshold": 0.8,
        "unlocked": unlocked,
        "licence_key": licence_key,
    });
    std::fs::write(
        &evidence_path,
        serde_json::to_string_pretty(&evidence).unwrap(),
    )
    .expect("rewrite judge evidence with calibration");
    report
}

// ---- backlog 971: the calibration gate is structural -----------------

// ---- backlog 973: config-identity completeness -----------------------

/// Rewrite every task's `response_model` in a persisted-and-reloadable
/// evidence fixture to `response_model` — the same "load, mutate, rewrite"
/// shape `agentic_judge_report_with_calibration` already uses.
fn prompt_report_with_response_model(
    root: &Path,
    model: &str,
    temperature: u32,
    response_model: &str,
) -> RunReport {
    let report = prompt_report_with_temperature(root, model, true, Some(temperature));
    let evidence_path = Path::new(&report.evals[0].artifacts[1]).to_path_buf();
    let mut evidence: Value =
        serde_json::from_str(&std::fs::read_to_string(&evidence_path).unwrap()).unwrap();
    for task in evidence["tasks"].as_array_mut().unwrap() {
        task["response_model"] = serde_json::json!(response_model);
    }
    std::fs::write(
        &evidence_path,
        serde_json::to_string_pretty(&evidence).unwrap(),
    )
    .expect("rewrite prompt evidence with a response_model override");
    report
}

/// Rewrite a persisted-and-reloadable prompt evidence fixture's one
/// task's `rubric_hash` — proving two runs whose corpora declared
/// different grading get a different `config_id`.
fn prompt_report_with_rubric_hash(
    root: &Path,
    model: &str,
    temperature: u32,
    rubric_hash: &str,
) -> RunReport {
    let report = prompt_report_with_temperature(root, model, true, Some(temperature));
    let evidence_path = Path::new(&report.evals[0].artifacts[1]).to_path_buf();
    let mut evidence: Value =
        serde_json::from_str(&std::fs::read_to_string(&evidence_path).unwrap()).unwrap();
    for task in evidence["tasks"].as_array_mut().unwrap() {
        task["rubric_hash"] = serde_json::json!(rubric_hash);
    }
    std::fs::write(
        &evidence_path,
        serde_json::to_string_pretty(&evidence).unwrap(),
    )
    .expect("rewrite prompt evidence with a rubric_hash override");
    report
}

// ---- backlog 974: attribution refusal ---------------------------------

/// Inject `harness`/`tool_allowlist` fields into a prompt report's
/// already-written evidence JSON, the same post-hoc-mutation technique
/// `compares_prompt_runs_by_class_breakdown` and
/// `missing_fixture_spec_path_does_not_abort_persistence` already use to
/// exercise evidence shapes `prompt_report`'s fixture doesn't cover.
fn set_harness_and_tools(report: &RunReport, harness: &str, tools: &[&str]) {
    let evidence_path = Path::new(&report.evals[0].artifacts[1]);
    let mut evidence: Value =
        serde_json::from_str(&std::fs::read_to_string(evidence_path).expect("read evidence"))
            .expect("evidence is JSON");
    evidence["harness"] = serde_json::json!(harness);
    evidence["tool_allowlist"] = serde_json::json!(tools);
    std::fs::write(
        evidence_path,
        format!("{}\n", serde_json::to_string_pretty(&evidence).unwrap()),
    )
    .expect("rewrite evidence with harness/tool_allowlist");
}

/// Force a stored run's `created_at_unix_ms` to an exact value —
/// deterministic control over insertion-order-independent tests
/// (`score_history`/pivot ordering) instead of relying on real wall-clock
/// gaps between sequential `persist_report` calls in the same test.
fn set_created_at(db: &Path, run_id: &str, created_at_unix_ms: i64) {
    let conn = open_initialized(db).expect("open db for timestamp fixup");
    conn.execute(
        "UPDATE run_records SET created_at_unix_ms = ?1 WHERE run_id = ?2",
        params![created_at_unix_ms, run_id],
    )
    .expect("fixup created_at_unix_ms");
}

fn scored_eval_report() -> EvalReport {
    EvalReport {
        id: "key-recall".to_string(),
        title: "Key recall".to_string(),
        score: Score {
            metric: "pr_review_key_recall",
            successes: 1,
            n: 1,
            point: Some(1.0),
            lower: 0.0,
            upper: 1.0,
            confidence: 0.95,
            method: "Wilson",
        },
        pass_at_k: None,
        artifacts: Vec::new(),
        notes: Vec::new(),
    }
}

fn typed_completed_outcome(eval: &EvalReport, allowed_for_quality: bool) -> TerminalOutcome {
    ordinary_terminal_outcome(OrdinaryTerminalInput {
        eval,
        reliability: None,
        allowed_for_quality,
        observed_model_provider: None,
        observed_model_name: None,
        observed_reasoning_effort: None,
        observed_harness_name: None,
        observed_harness_version: None,
        observed_composition: None,
        judge_calibration_status: None,
        usage: UsageFields::default(),
        decision: None,
    })
}

fn typed_reliability_outcome(class: &str, code: &str) -> TerminalOutcome {
    let eval = scored_eval_report();
    ordinary_terminal_outcome(OrdinaryTerminalInput {
        eval: &eval,
        reliability: Some((class.to_string(), code.to_string(), false)),
        allowed_for_quality: true,
        observed_model_provider: None,
        observed_model_name: None,
        observed_reasoning_effort: None,
        observed_harness_name: None,
        observed_harness_version: None,
        observed_composition: None,
        judge_calibration_status: None,
        usage: UsageFields::default(),
        decision: None,
    })
}
