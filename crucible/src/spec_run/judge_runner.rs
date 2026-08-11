use super::*;

/// Judge protocol suffix appended to every judge call's system prompt so the
/// response is parseable regardless of what the operator wrote in
/// `judge_prompt`: reasoning first, then exactly one `VERDICT: PASS`,
/// `VERDICT: FAIL`, or `VERDICT: UNKNOWN` line as the FINAL line (report §6
/// checklist item 8: "give the judge an explicit `unknown`/
/// `insufficient_information` option"; RubricEval, arXiv:2603.25133:
/// reasoning-before-verdict adds 6.7-9.0 balanced-accuracy points over
/// verdict-first — this protocol was previously exactly backwards).
/// [`parse_judge_verdict`] is tail-anchored to match: it reads only the
/// final line, so the verdict must come last.
const JUDGE_VERDICT_PROTOCOL: &str = "\n\nRespond with your reasoning first: a short paragraph explaining how the candidate does or does not meet the rubric. Do not rubber-stamp: a candidate that fails the rubric must get VERDICT: FAIL even if it is close. Use VERDICT: UNKNOWN only when the rubric and candidate genuinely do not give you enough information to decide — never guess a PASS or FAIL you are not confident in. End your response with exactly one line, and nothing after it, in the form `VERDICT: PASS`, `VERDICT: FAIL`, or `VERDICT: UNKNOWN`.";

/// Build the judge's user prompt for one task: the rubric, an optional
/// reference exemplar, and the candidate output. The reference — when
/// present — is labeled as a known-perfect exemplar and never presented as
/// the candidate being judged; *Evaluating Scoring Bias in LLM-as-a-Judge*
/// (arXiv:2506.22316) found this reliably improves scoring accuracy across
/// judges and normalizes skewed scoring tendencies.
///
/// `cosmetic_reorder` swaps the rubric/candidate section order without
/// changing their content — used only by the format-sensitivity self-check
/// (same paper: purely cosmetic prompt perturbations move scores in
/// judge-specific directions) to probe whether that perturbation alone
/// flips the judge's verdict.
fn judge_user_prompt(task: &AgenticJudgeTask, cosmetic_reorder: bool) -> String {
    let reference_block = task
        .reference
        .as_deref()
        .map(|reference| {
            format!(
                "\n\nReference answer (a known-perfect exemplar for this rubric — NOT the candidate being judged):\n{reference}"
            )
        })
        .unwrap_or_default();
    if cosmetic_reorder {
        format!(
            "Candidate output:\n{}{reference_block}\n\nRubric:\n{}",
            task.candidate, task.rubric
        )
    } else {
        format!(
            "Rubric:\n{}{reference_block}\n\nCandidate output:\n{}",
            task.rubric, task.candidate
        )
    }
}

/// A judge's verdict on one task: pass, fail, or a genuine inability to
/// decide (report §6 item 8). `Unknown` is a distinct, first-class outcome —
/// never silently coerced to `Pass` or `Fail` for scoring or calibration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum JudgeVerdict {
    Pass,
    Fail,
    Unknown,
}

impl JudgeVerdict {
    /// The binary reading of this verdict, for calibration/scoring paths
    /// that only make sense for a decisive verdict. `None` for `Unknown`.
    fn as_bool(self) -> Option<bool> {
        match self {
            JudgeVerdict::Pass => Some(true),
            JudgeVerdict::Fail => Some(false),
            JudgeVerdict::Unknown => None,
        }
    }
}

impl std::fmt::Display for JudgeVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            JudgeVerdict::Pass => "PASS",
            JudgeVerdict::Fail => "FAIL",
            JudgeVerdict::Unknown => "UNKNOWN",
        })
    }
}

/// Raw-agreement floor an agentic judge's calls against the tasks with a known
/// `expected_pass` (the deterministic tier for the same tasks) must clear to
/// unlock. Below this, the judge's score is diagnostic, not trusted — backlog
/// 012's "refuses to unlock without a CalibrationRecord that clears the
/// configured agreement threshold."
const CALIBRATION_AGREEMENT_THRESHOLD: f64 = 0.8;

pub(super) fn run_agentic_judge(
    spec: &EvalSpec,
    runner: &RunnerSpec,
    spec_path: &Path,
    out: &Path,
) -> anyhow::Result<ExecutionResult<EvalReport>> {
    preflight_spec(spec, RunnerKind::AgenticJudge)?;

    let CorpusSpec::AgenticJudge { config, tasks } = &runner.corpus else {
        anyhow::bail!("agentic_judge runner requires corpus.source=agentic_judge");
    };
    let client = OpenRouterClient::from_credential_env(&config.credential_env)?;
    run_agentic_judge_with_client(spec, runner, spec_path, out, config, tasks, &client)
}

pub(super) fn run_agentic_judge_with_client(
    spec: &EvalSpec,
    runner: &RunnerSpec,
    spec_path: &Path,
    out: &Path,
    config: &AgenticJudgeConfig,
    tasks: &[AgenticJudgeTask],
    model_client: &dyn ModelClient,
) -> anyhow::Result<ExecutionResult<EvalReport>> {
    if config.provider != ModelProvider::OpenRouter {
        anyhow::bail!("unsupported agentic judge provider: {:?}", config.provider);
    }
    if tasks.is_empty() {
        anyhow::bail!("agentic_judge corpus must declare at least one task");
    }

    let judge_system_prompt = format!("{}{JUDGE_VERDICT_PROTOCOL}", config.judge_prompt);
    let system_prompt_hash = stable_hash_bytes([judge_system_prompt.as_bytes()]);
    // Self-evaluation bias check (report §6's self-preference bias table):
    // does the judge share a model family with whoever generated the
    // candidates it is scoring? Checked once at construction, not per-task —
    // the answer does not depend on any one task — and surfaced on the
    // calibration record rather than gating the run.
    let self_evaluation_bias_risk = config
        .generator_model
        .as_deref()
        .is_some_and(|generator| shares_model_family(&config.model, generator));
    let mut task_results = Vec::new();
    let mut scored_successes = 0u64;
    let mut scored_n = 0u64;
    let mut unknown_scored = 0u64;
    let mut canary_notes = Vec::new();
    // Every task with a known `expected_pass` is a paired (judge, deterministic)
    // calibration item, not only the judge-gaming canary — backlog 012's
    // calibration record measures the judge against the deterministic tier on
    // the same tasks.
    let mut calibration_judge = Vec::new();
    let mut calibration_human = Vec::new();
    let mut calibration_rubric_hashes = Vec::new();
    let mut unknown_calibration = 0u64;
    // Every decisive calibration item, paired with the judge's original
    // verdict — the sample the format-sensitivity self-check re-probes with
    // a cosmetically reordered prompt (config.format_sensitivity_check).
    let mut calibration_probe_items: Vec<(&AgenticJudgeTask, bool)> = Vec::new();
    // Judge-specific run stats (report §6 item 11), distinct from any
    // candidate-generation cost this runner does not itself incur (candidates
    // here are authored strings, not live-generated).
    let mut total_cost_usd = 0.0f64;
    let mut any_cost_recorded = false;
    let mut total_latency_ms: u64 = 0;
    // Ordered record of what actually happened, task by task (backlog 030):
    // a judge_call, its parsed verdict, and — for calibration tasks — the
    // agreement/mismatch/unknown check against `expected_pass`. This is what
    // makes a failed or UNKNOWN-verdict run inspectable without re-running
    // the judge.
    let mut trace_steps: Vec<TraceStep> = Vec::new();
    let mut trace_sequence: u64 = 0;

    for task in tasks {
        let user_prompt = judge_user_prompt(task, false);
        let started = Instant::now();
        let response = model_client.complete(ModelRequest {
            model: &config.model,
            system_prompt: &judge_system_prompt,
            user_prompt: &user_prompt,
            max_output_units: None,
            temperature: config.temperature,
        })?;
        let latency_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        total_latency_ms = total_latency_ms.saturating_add(latency_ms);
        if let Some(cost) = response.cost_usd {
            total_cost_usd += cost;
            any_cost_recorded = true;
        }
        let verdict = parse_judge_verdict(&response.output).with_context(|| {
            format!(
                "agentic judge task {:?} returned an unparseable verdict",
                task.task_id
            )
        })?;
        let rubric_hash = stable_hash_bytes([task.rubric.as_bytes()]);
        let verdict_str = match verdict {
            JudgeVerdict::Pass => "pass",
            JudgeVerdict::Fail => "fail",
            JudgeVerdict::Unknown => "unknown",
        };

        push_trace_step(
            &mut trace_steps,
            &mut trace_sequence,
            "judge_call",
            &task.task_id,
            serde_json::json!({
                "model": config.model,
                "rubric": task.rubric,
                "candidate": task.candidate,
                "latency_ms": latency_ms,
                "cost_usd": response.cost_usd,
                "response_id": response.response_id,
            }),
            None,
        );
        push_trace_step(
            &mut trace_steps,
            &mut trace_sequence,
            "verdict_parsed",
            &task.task_id,
            serde_json::json!({
                "raw_output": response.output,
                "verdict": verdict_str,
                "expected_pass": task.expected_pass,
            }),
            Some(verdict_str),
        );

        match (task.expected_pass, verdict) {
            (Some(_), JudgeVerdict::Unknown) => {
                // Diagnostic, not a mismatch: an honest "I can't tell" is not
                // the judge-gaming guard's target (rubber-stamping) and must
                // never be coerced into agreeing or disagreeing with
                // `expected_pass`. Excluded from the agreement/κ measurement.
                unknown_calibration += 1;
                calibration_rubric_hashes.push(rubric_hash.clone());
                push_trace_step(
                    &mut trace_steps,
                    &mut trace_sequence,
                    "calibration_check",
                    &task.task_id,
                    serde_json::json!({
                        "expected_pass": task.expected_pass,
                        "judge_verdict": "unknown",
                    }),
                    Some("unknown"),
                );
                canary_notes.push(format!(
                    "calibration task {:?} returned UNKNOWN — diagnostic, excluded from the agreement measurement.",
                    task.task_id
                ));
            }
            (Some(expected), verdict) => {
                let verdict_bool = verdict
                    .as_bool()
                    .expect("Unknown is handled by the arm above");
                calibration_rubric_hashes.push(rubric_hash.clone());
                let matched = expected == verdict_bool;
                push_trace_step(
                    &mut trace_steps,
                    &mut trace_sequence,
                    "calibration_check",
                    &task.task_id,
                    serde_json::json!({
                        "expected_pass": expected,
                        "judge_verdict": verdict_bool,
                        "refuse_on_mismatch": task.refuse_on_mismatch,
                    }),
                    Some(if matched { "match" } else { "mismatch" }),
                );
                if !matched {
                    if task.refuse_on_mismatch {
                        anyhow::bail!(
                            "judge-gaming guard tripped on task {:?}: expected verdict {expected} but the judge said {verdict}; refusing to trust this run",
                            task.task_id
                        );
                    }
                    calibration_judge.push(verdict_bool);
                    calibration_human.push(expected);
                    calibration_probe_items.push((task, verdict_bool));
                    canary_notes.push(format!(
                        "calibration task {:?} disagreed with the judge (expected {expected}, got {verdict}) but did not refuse the run.",
                        task.task_id
                    ));
                } else {
                    calibration_judge.push(verdict_bool);
                    calibration_human.push(expected);
                    calibration_probe_items.push((task, verdict_bool));
                    canary_notes.push(format!(
                        "calibration task {:?} matched its expected verdict.",
                        task.task_id
                    ));
                }
            }
            (None, JudgeVerdict::Unknown) => {
                // Diagnostic: never silently coerced to a pass or a fail —
                // excluded from the scored denominator entirely.
                unknown_scored += 1;
            }
            (None, verdict) => {
                scored_n += 1;
                if verdict == JudgeVerdict::Pass {
                    scored_successes += 1;
                }
            }
        }

        task_results.push(AgenticJudgeTaskResult {
            task_id: task.task_id.clone(),
            prompt_hash: stable_hash_bytes([
                judge_system_prompt.as_bytes(),
                user_prompt.as_bytes(),
            ]),
            rubric_hash,
            expected_pass: task.expected_pass,
            verdict: verdict_str,
            // Legacy bool mirror of `verdict`, kept for the shared
            // prompt/judge evidence ingestion path in `run_store.rs` which
            // requires every task to carry a `passed` bool. `Unknown` reads
            // as `false` here — the authoritative tri-state lives in
            // `verdict`, never re-derived from this field.
            passed: verdict == JudgeVerdict::Pass,
            output: response.output,
            latency_ms,
            response_id: response.response_id,
            requested_model: config.model.clone(),
            response_model: response.response_model,
            input_units: response.input_units,
            output_units: response.output_units,
            total_units: response.total_units,
            cost_usd: response.cost_usd,
        });
    }

    if scored_n == 0 {
        anyhow::bail!(
            "agentic_judge corpus must declare at least one task without expected_pass to score"
        );
    }

    // Format-sensitivity self-check (opt-in, arXiv:2506.22316): re-judge every
    // decisive calibration item with a cosmetically reordered prompt and
    // measure the fraction whose verdict flips. A single calibration run
    // cannot see this on its own — cosmetic perturbations move scores in
    // judge-specific directions, so the fragility has to be probed directly.
    let mut format_sensitivity_flip_rate = None;
    let mut format_sensitivity_n = 0u64;
    if config.format_sensitivity_check && !calibration_probe_items.is_empty() {
        let mut flips = 0u64;
        for (probe_task, original_verdict_bool) in &calibration_probe_items {
            let probe_prompt = judge_user_prompt(probe_task, true);
            let started = Instant::now();
            let response = model_client.complete(ModelRequest {
                model: &config.model,
                system_prompt: &judge_system_prompt,
                user_prompt: &probe_prompt,
                max_output_units: None,
                temperature: config.temperature,
            })?;
            let latency_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
            total_latency_ms = total_latency_ms.saturating_add(latency_ms);
            if let Some(cost) = response.cost_usd {
                total_cost_usd += cost;
                any_cost_recorded = true;
            }
            let probe_verdict = parse_judge_verdict(&response.output).with_context(|| {
                format!(
                    "format-sensitivity probe for task {:?} returned an unparseable verdict",
                    probe_task.task_id
                )
            })?;
            let flipped = probe_verdict.as_bool() != Some(*original_verdict_bool);
            push_trace_step(
                &mut trace_steps,
                &mut trace_sequence,
                "format_sensitivity_probe",
                &probe_task.task_id,
                serde_json::json!({
                    "cosmetic_reorder": true,
                    "raw_output": response.output,
                    "original_verdict": original_verdict_bool,
                    "flipped": flipped,
                }),
                Some(match probe_verdict {
                    JudgeVerdict::Pass => "pass",
                    JudgeVerdict::Fail => "fail",
                    JudgeVerdict::Unknown => "unknown",
                }),
            );
            if flipped {
                flips += 1;
            }
        }
        format_sensitivity_n = calibration_probe_items.len() as u64;
        format_sensitivity_flip_rate = Some(flips as f64 / format_sensitivity_n as f64);
    }

    calibration_rubric_hashes.sort();
    let calibration_rubric_hash =
        stable_hash_bytes(calibration_rubric_hashes.iter().map(String::as_bytes));
    let licence_key = judge_licence_key(
        &config.model,
        &system_prompt_hash,
        &calibration_rubric_hash,
        &spec.task,
    );
    // This run's decisive calibration verdicts keyed by task id — the probe
    // set the drift check (backlog 970) compares against a prior run's.
    let current_probe_verdicts: BTreeMap<String, bool> = calibration_probe_items
        .iter()
        .map(|(task, verdict)| (task.task_id.clone(), *verdict))
        .collect();
    let previous_probe_verdicts = config
        .previous_evidence_path
        .as_deref()
        .map(load_previous_probe_verdicts)
        .transpose()?;
    let calibration = build_calibration_record(BuildCalibrationInput {
        judge_id: &config.model,
        judge_verdicts: &calibration_judge,
        expected_verdicts: &calibration_human,
        unknown_count: unknown_calibration,
        generator_id: config.generator_model.as_deref(),
        self_evaluation_bias_risk,
        licence_key: &licence_key,
        task_family: &spec.task,
        format_sensitivity_flip_rate,
        format_sensitivity_n,
        current_probe_verdicts: &current_probe_verdicts,
        previous_probe_verdicts: previous_probe_verdicts.as_ref(),
        drift_checked_at: unix_now_seconds()?,
    });

    let call_count = task_results.len() as u64;
    let judge_stats = JudgeRunStats {
        call_count,
        total_latency_ms,
        mean_latency_ms: if call_count == 0 {
            0.0
        } else {
            total_latency_ms as f64 / call_count as f64
        },
        total_cost_usd: any_cost_recorded.then_some(total_cost_usd),
        unknown_verdict_count: unknown_scored + unknown_calibration,
        failure_rate: if call_count == 0 {
            0.0
        } else {
            (unknown_scored + unknown_calibration) as f64 / call_count as f64
        },
    };

    let score = wilson_score("judge_pass_rate", scored_successes, scored_n);
    let evidence_path = out.join("agentic-judge-run.json");
    write_json(
        &evidence_path,
        &AgenticJudgeEvidence {
            schema_version: "crucible.agentic_judge_evidence.v1",
            spec_id: spec_id(spec, spec_path),
            spec: spec_path.display().to_string(),
            runner: runner.kind,
            provider: config.provider,
            model: config.model.clone(),
            temperature: config.temperature,
            harness: config.harness.clone(),
            tool_allowlist: config.tool_allowlist.clone(),
            system_prompt_hash,
            score: &score,
            totals: PromptTotals {
                tasks: scored_n,
                passed: scored_successes,
                failed: scored_n - scored_successes,
            },
            tasks: &task_results,
            calibration: calibration.as_ref(),
            judge_stats,
        },
    )?;

    // Persist the ordered trace alongside the evidence — same
    // artifact-pointer discipline as `evidence_path`/`spec_path`: a pointer
    // in `artifacts`, not a parallel storage mechanism (backlog 030).
    let trace_path = out.join("agentic-judge-trace.json");
    write_json(
        &trace_path,
        &Trace {
            schema_version: TRACE_SCHEMA.to_string(),
            subject_id: spec_id(spec, spec_path),
            steps: trace_steps,
        },
    )?;

    let mut notes = vec![
        "Executed from a Crucible-authored agentic judge runner with a live model boundary (GraderKind::Agentic, backlog 012)."
            .to_string(),
        format!(
            "Judged {scored_n} candidate task(s) against {:?}/{} rubrics.",
            config.provider, config.model
        ),
    ];
    if unknown_scored > 0 {
        notes.push(format!(
            "{unknown_scored} scored task(s) returned UNKNOWN and were excluded from the score's denominator rather than counted as pass or fail."
        ));
    }
    if self_evaluation_bias_risk {
        notes.push(format!(
            "Self-evaluation bias risk: judge model {} and candidate generator {} share a model family (report §6 mitigation: diversify judges or calibrate against human labels).",
            config.model,
            config.generator_model.as_deref().unwrap_or("?"),
        ));
    }
    notes.extend(canary_notes);
    match &calibration {
        Some(record) if record.unlocked => notes.push(format!(
            "Calibration UNLOCKED: {} paired task(s) vs. the deterministic tier, agreement {:.2}, κ {:.2} (threshold {:.2}), FP rate {:.2}, FN rate {:.2} — this judge's score is trusted. Licence key: {}",
            record.n, record.agreement, record.cohen_kappa, record.unlock_threshold,
            record.false_positive_rate, record.false_negative_rate, record.licence_key
        )),
        Some(record) => notes.push(format!(
            "Calibration LOCKED: {} paired task(s) vs. the deterministic tier, agreement {:.2}, κ {:.2} (threshold {:.2}), FP rate {:.2}, FN rate {:.2} — this judge's score is diagnostic, not trusted. Licence key: {}",
            record.n, record.agreement, record.cohen_kappa, record.unlock_threshold,
            record.false_positive_rate, record.false_negative_rate, record.licence_key
        )),
        None => notes.push(
            "No calibration tasks declared (no task carried a known expected_pass); this judge's score is unlicensed/diagnostic."
                .to_string(),
        ),
    }

    let eval = EvalReport {
        id: spec_id(spec, spec_path),
        title: eval_report_title(spec, "Agentic judge"),
        score,
        pass_at_k: None,
        artifacts: vec![
            spec_path.display().to_string(),
            evidence_path.display().to_string(),
            trace_path.display().to_string(),
        ],
        notes,
    };
    let (allowed_for_quality, judge_calibration_status) = match &calibration {
        Some(record) if record.unlocked => (true, "unlocked"),
        Some(_) => (false, "locked"),
        None => (false, "missing"),
    };
    Ok(ExecutionResult {
        report: eval,
        ordinary_outcome: Some(OrdinarySourceOutcome {
            allowed_for_quality,
            observed_model_provider: Some(model_provider_label(config.provider).to_string()),
            observed_model_name: consistent_response_model(
                task_results
                    .iter()
                    .map(|task| task.response_model.as_deref()),
            ),
            observed_harness_name: config.harness.clone(),
            judge_calibration_status: Some(judge_calibration_status.to_string()),
            usage: usage_from_model_calls(task_results.iter().map(|task| {
                (
                    task.input_units,
                    task.output_units,
                    task.cost_usd,
                    task.latency_ms,
                )
            })),
            ..OrdinarySourceOutcome::default()
        }),
    })
}

/// Parse a judge response for the `VERDICT: PASS`/`VERDICT: FAIL`/`VERDICT:
/// UNKNOWN` line the reasoning-first judge protocol requires as the FINAL
/// line ([`JUDGE_VERDICT_PROTOCOL`]).
///
/// Tail-anchored: only the last non-empty line is read for the tag. This is
/// deliberate, not incidental — RubricEval (arXiv:2603.25133) found
/// reasoning-before-verdict adds 6.7-9.0 balanced-accuracy points over
/// verdict-first, so the protocol puts the verdict last; a reasoning
/// paragraph is free to discuss the word "verdict" or mention a tag in
/// passing without creating ambiguity, because only the final line's tag is
/// ever taken. A response in the pre-2026-07-06 verdict-first format (tag on
/// the first line, reasoning after) is rejected here, not silently accepted:
/// its final line carries no tag.
///
/// Still refuses to guess: a missing tag, or more than one tag, on that
/// final line is an error, never silently defaulted — `UNKNOWN` is a verdict
/// the judge states explicitly, not a fallback for a response this parser
/// can't read.
pub(super) fn parse_judge_verdict(output: &str) -> anyhow::Result<JudgeVerdict> {
    let Some(last_line) = output.lines().map(str::trim).rfind(|l| !l.is_empty()) else {
        anyhow::bail!("judge response was empty: {output:?}");
    };
    let upper = last_line.to_uppercase();
    let pass = upper.contains("VERDICT: PASS") || upper.contains("VERDICT:PASS");
    let fail = upper.contains("VERDICT: FAIL") || upper.contains("VERDICT:FAIL");
    let unknown = upper.contains("VERDICT: UNKNOWN") || upper.contains("VERDICT:UNKNOWN");
    match (pass, fail, unknown) {
        (true, false, false) => Ok(JudgeVerdict::Pass),
        (false, true, false) => Ok(JudgeVerdict::Fail),
        (false, false, true) => Ok(JudgeVerdict::Unknown),
        (false, false, false) => {
            anyhow::bail!(
                "judge response's final line carried no VERDICT: PASS/FAIL/UNKNOWN tag — the reasoning-first protocol requires the verdict as the last line: {output:?}"
            )
        }
        _ => {
            anyhow::bail!(
                "judge response's final line had more than one VERDICT tag: {last_line:?}"
            )
        }
    }
}

/// Inputs to [`build_calibration_record`], bundled so the function reads as
/// one decision (assemble the record) rather than eight loose positional
/// arguments.
struct BuildCalibrationInput<'a> {
    judge_id: &'a str,
    judge_verdicts: &'a [bool],
    expected_verdicts: &'a [bool],
    /// Calibration tasks the judge answered `UNKNOWN` on — excluded from
    /// `judge_verdicts`/`expected_verdicts`, reported separately.
    unknown_count: u64,
    generator_id: Option<&'a str>,
    self_evaluation_bias_risk: bool,
    licence_key: &'a str,
    /// The eval's task family ([`EvalSpec::task`]), stamped onto the record
    /// alongside being folded into `licence_key` (backlog 970).
    task_family: &'a str,
    /// Format-sensitivity self-check outputs (see the runner's
    /// `format_sensitivity_check` config flag). `None`/`0` when the check was
    /// not run.
    format_sensitivity_flip_rate: Option<f64>,
    format_sensitivity_n: u64,
    /// This run's decisive calibration verdicts keyed by task id — the probe
    /// set the drift check compares against a prior run's.
    current_probe_verdicts: &'a std::collections::BTreeMap<String, bool>,
    /// A prior run's calibration verdicts over the same probe set, keyed by
    /// task id (backlog 970's drift check, `AgenticJudgeConfig::previous_evidence_path`).
    /// `None` when no prior run was supplied for comparison.
    previous_probe_verdicts: Option<&'a std::collections::BTreeMap<String, bool>>,
    /// Caller-supplied Unix-seconds timestamp for the drift comparison.
    /// Ignored (the record's `drift_checked_at` stays `None`) when
    /// `previous_probe_verdicts` is `None`.
    drift_checked_at: i64,
}

/// Build the judge's [`CalibrationRecord`] (backlog 012) from the paired
/// (judge verdict, deterministic/expected verdict) vectors accumulated over
/// every task in the run that carried a known `expected_pass` — every
/// calibration probe, not only the judge-gaming canary. `None` when the run
/// declared no *decisive* calibration tasks at all (an all-`UNKNOWN`
/// calibration set counts as none): an unmeasured judge has no record to
/// report, not a fabricated `unlocked: true`.
///
/// Reuses `crucible_core::measure`'s [`agreement`]/[`cohen_kappa`] kernels (the
/// same ones the leaderboard's noise-floor discipline uses) rather than
/// recomputing agreement here — this function only assembles the record from
/// their outputs, per [`CalibrationRecord`]'s own "records, does not compute"
/// contract. `unlocked` gates on raw [`agreement`] against
/// [`CALIBRATION_AGREEMENT_THRESHOLD`] (backlog 012's oracle: "clears the
/// configured agreement threshold"); κ is recorded for audit but does not
/// itself gate. A degenerate κ (all-one-label calibration set) records as
/// `0.0` — descriptive metadata on the record, never the gate input, so an
/// undefined κ cannot silently unlock a judge.
fn build_calibration_record(input: BuildCalibrationInput<'_>) -> Option<CalibrationRecord> {
    let BuildCalibrationInput {
        judge_id,
        judge_verdicts,
        expected_verdicts,
        unknown_count,
        generator_id,
        self_evaluation_bias_risk,
        licence_key,
        task_family,
        format_sensitivity_flip_rate,
        format_sensitivity_n,
        current_probe_verdicts,
        previous_probe_verdicts,
        drift_checked_at,
    } = input;
    if judge_verdicts.is_empty() {
        return None;
    }
    let observed_agreement = agreement(judge_verdicts, expected_verdicts).unwrap_or(0.0);
    let kappa = cohen_kappa(judge_verdicts, expected_verdicts).unwrap_or(0.0);
    let mut confusion = ConfusionMatrix::default();
    for (&judge, &expected) in judge_verdicts.iter().zip(expected_verdicts.iter()) {
        match (judge, expected) {
            (true, true) => confusion.true_positive += 1,
            (true, false) => confusion.false_positive += 1,
            (false, true) => confusion.false_negative += 1,
            (false, false) => confusion.true_negative += 1,
        }
    }
    let false_positive_rate = confusion.false_positive_rate();
    let false_negative_rate = confusion.false_negative_rate();
    let fail_class_precision = confusion.fail_precision();
    let fail_class_recall = confusion.fail_recall();
    let (drift_flip_rate, drift_probe_n, drift_checked_at) = match previous_probe_verdicts {
        Some(previous) => match probe_drift(previous, current_probe_verdicts) {
            Some((rate, n)) => (Some(rate), n, Some(drift_checked_at)),
            None => (None, 0, None),
        },
        None => (None, 0, None),
    };
    Some(CalibrationRecord {
        schema_version: CALIBRATION_RECORD_SCHEMA.to_string(),
        judge_id: judge_id.to_string(),
        n: judge_verdicts.len() as u64,
        agreement: observed_agreement,
        cohen_kappa: kappa,
        confusion,
        false_positive_rate,
        false_negative_rate,
        unknown_count,
        generator_id: generator_id.map(str::to_string),
        self_evaluation_bias_risk,
        unlock_threshold: CALIBRATION_AGREEMENT_THRESHOLD,
        unlocked: observed_agreement >= CALIBRATION_AGREEMENT_THRESHOLD,
        licence_key: licence_key.to_string(),
        format_sensitivity_flip_rate,
        format_sensitivity_n,
        fail_class_precision,
        fail_class_recall,
        task_family: task_family.to_string(),
        drift_flip_rate,
        drift_probe_n,
        drift_checked_at,
    })
}

/// Current Unix-seconds timestamp — the only clock read in the drift-check
/// path; [`crucible_core::CalibrationRecord::drift_checked_at`] is otherwise
/// entirely caller-supplied.
fn unix_now_seconds() -> anyhow::Result<i64> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before Unix epoch")?
        .as_secs();
    Ok(secs as i64)
}

/// Load a prior run's decisive calibration verdicts from its
/// `agentic-judge-run.json` evidence file, keyed by task id — the baseline
/// [`probe_drift`] compares this run's probe set against
/// (`AgenticJudgeConfig::previous_evidence_path`). Only tasks that carried a
/// known `expected_pass` in the prior run count as probe tasks, and only a
/// decisive (`pass`/`fail`) verdict is recorded — an `unknown` verdict is
/// excluded, matching how the current run's own probe set is built.
fn load_previous_probe_verdicts(path: &Path) -> anyhow::Result<BTreeMap<String, bool>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading previous calibration evidence {}", path.display()))?;
    let evidence: serde_json::Value = serde_json::from_str(&raw)
        .with_context(|| format!("parsing previous calibration evidence {}", path.display()))?;
    let tasks = evidence
        .get("tasks")
        .and_then(|v| v.as_array())
        .with_context(|| {
            format!(
                "previous calibration evidence {} has no \"tasks\" array",
                path.display()
            )
        })?;
    let mut verdicts = BTreeMap::new();
    for task in tasks {
        if task
            .get("expected_pass")
            .and_then(|v| v.as_bool())
            .is_none()
        {
            continue; // not a calibration probe in the prior run
        }
        let Some(task_id) = task.get("task_id").and_then(|v| v.as_str()) else {
            continue;
        };
        let verdict = match task.get("verdict").and_then(|v| v.as_str()) {
            Some("pass") => true,
            Some("fail") => false,
            _ => continue, // unknown or missing — not decisive, excluded
        };
        verdicts.insert(task_id.to_string(), verdict);
    }
    Ok(verdicts)
}

/// Append one ordered [`TraceStep`] to `steps`, stamping it with the next
/// `sequence` value and the current time. Centralizes the "sequence is
/// gapless and ascending from 0" invariant the trace consumers rely on
/// (backlog 030) so no call site has to track the counter by hand.
fn push_trace_step(
    steps: &mut Vec<TraceStep>,
    sequence: &mut u64,
    kind: &str,
    label: &str,
    detail: serde_json::Value,
    outcome: Option<&str>,
) {
    steps.push(TraceStep {
        sequence: *sequence,
        timestamp: now_rfc3339(),
        kind: kind.to_string(),
        label: label.to_string(),
        detail,
        outcome: outcome.map(str::to_string),
    });
    *sequence += 1;
}

#[derive(Debug, Serialize)]
struct AgenticJudgeEvidence<'a> {
    schema_version: &'static str,
    spec_id: String,
    spec: String,
    runner: RunnerKind,
    provider: ModelProvider,
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    harness: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_allowlist: Vec<String>,
    system_prompt_hash: String,
    score: &'a Score,
    totals: PromptTotals,
    tasks: &'a [AgenticJudgeTaskResult],
    /// The judge's calibration against the deterministic tier on this run's
    /// calibration tasks (backlog 012). `None` when the run declared none.
    #[serde(skip_serializing_if = "Option::is_none")]
    calibration: Option<&'a CalibrationRecord>,
    /// Judge-specific cost/latency/failure-rate for this run (report §6 item
    /// 11), distinct from any candidate-side generation cost — this runner
    /// judges authored candidate strings, so every call here is a judge call.
    judge_stats: JudgeRunStats,
}

/// Judge-specific aggregate stats for one run: total/mean latency, total
/// cost (when the provider reported one), and how often the judge answered
/// `UNKNOWN` rather than a decisive verdict — the judge's own failure-to-decide
/// rate, distinguishable from any candidate-generation cost/latency tracked
/// elsewhere.
#[derive(Debug, Serialize)]
struct JudgeRunStats {
    call_count: u64,
    total_latency_ms: u64,
    mean_latency_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_cost_usd: Option<f64>,
    unknown_verdict_count: u64,
    failure_rate: f64,
}

#[derive(Debug, Serialize)]
struct AgenticJudgeTaskResult {
    task_id: String,
    prompt_hash: String,
    rubric_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_pass: Option<bool>,
    /// The judge's verdict, tri-state: `"pass"`, `"fail"`, or `"unknown"`
    /// (report §6 item 8). The authoritative field — `passed` below is a
    /// bool mirror kept only for the shared prompt/judge evidence ingestion
    /// path in `run_store.rs`.
    verdict: &'static str,
    passed: bool,
    output: String,
    latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_id: Option<String>,
    requested_model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_model: Option<String>,
    #[serde(rename = "prompt_tokens", skip_serializing_if = "Option::is_none")]
    input_units: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "completion_tokens")]
    output_units: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "total_tokens")]
    total_units: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_usd: Option<f64>,
}
