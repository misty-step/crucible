---
name: crucible
description: Run and extend Crucible evals. Use when an agent needs to author, run, grade, adjudicate, export, or report Crucible code-review evals from this repo.
---

# Crucible Verification Skill

Crucible owns eval artifacts, judgment queues, uncertainty, and exports. The
first family is agentic code-review quality over Cerberus findings and
Threshold/Harbor scorer keys.

## Start Here

Read `VISION.md` and `AGENTS.md` before changing eval semantics, grader
boundaries, runner boundaries, exports, or UI. Raw model outputs and raw diffs
must stay under `runs/` unless deliberately committed as sanitized fixtures under
`crucible*/tests/fixtures/`.

## Verify Before You Spend: `crucible doctor`

Before running anything below that calls a real OpenRouter model, run the
push-button onboarding check (crucible-911):

```sh
cargo run -p crucible -- doctor --json
```

`doctor` proves five things without any network call: the CLI itself is
invocable, the stdio MCP server initializes and lists its tools, `crucible
serve` binds a port and returns a working `/api/specs`, the SQLite run ledger
can be created under `runs/`, and whether `OPENROUTER_API_KEY` is set (a
`warn`, never a `fail`, when absent — presence only, the value is never
printed). A broken check exits non-zero and names itself in the `checks`
array; a cold agent should treat a non-zero `doctor` exit as "fix this first,"
not "OPENROUTER_API_KEY is missing" — that specific gap is always `warn`.

## Operator Onboarding: Crucible In 10 Minutes

When the operator asks "how do I actually define and run a benchmark?", start
with [`docs/operator-walkthrough.md`](docs/operator-walkthrough.md). It walks a
cold reader through the smallest useful Crucible loop:

```sh
cargo run -p crucible -- validate evals/operator-micro-benchmark-v0.json --json

cargo run -p crucible -- run evals/operator-micro-benchmark-v0.json \
  --models deepseek/deepseek-v4-flash,z-ai/glm-5.2 \
  --out runs/local/crucible-101/final \
  --db runs/local/crucible-101/final.sqlite \
  --json

cargo run -p crucible -- runs compare \
  --benchmark operator-micro-benchmark-v0 \
  --left deepseek/deepseek-v4-flash \
  --right z-ai/glm-5.2 \
  --db runs/local/crucible-101/final.sqlite \
  --json

cargo run -p crucible -- serve \
  --db runs/local/crucible-101/final.sqlite \
  --specs evals \
  --port 4174
```

The expected operator-level readout is: DeepSeek and GLM both produce stored
run receipts, task-level pass/fail verdicts are visible in the UI's Receipts
view, and the paired comparison reports any tiny-sample delta as inside the
noise floor unless it is actually defensible.

## Author A New Eval Spec (No Hand-Written JSON)

`crucible author` assembles a valid `EvalSpec` from flags — a scriptable,
cold-agent-friendly path — or a guided `--interactive` stdin/stdout prompt
flow (plain `read_line`, no TUI dependency). Either way it runs the assembled
spec through the exact same validation `crucible validate` performs and
prints `{valid, runnable, errors, warnings}` before saving; an invalid
assembly is refused and leaves no file behind.

```sh
cargo run -p crucible -- author \
  --id my-eval-v0 \
  --task-family prompt-smoke \
  --runner-kind prompt_benchmark \
  --prompt-model openrouter/auto \
  --prompt-system-prompt "Answer exactly." \
  --prompt-task-id marker-echo \
  --prompt-task-prompt "Reply with crucible-smoke" \
  --prompt-expectation-kind contains \
  --prompt-expectation-value crucible-smoke \
  --out evals/my-eval-v0.json \
  --json
```

Or walk through the same fields interactively:

```sh
cargo run -p crucible -- author --interactive --out evals/my-eval-v0.json
```

Covers `key_recall` (over a Daedalus `trials.jsonl` corpus, `--key-recall-*`
flags) and `prompt_benchmark` (`--prompt-*` flags, one authored task per
invocation — hand-edit the `tasks` array or re-run `author` for additional
tasks). `agentic_judge` authoring is a documented candidate follow-up:
its judge-gaming canary and calibration-probe shape need a richer prompt
flow than this pass's flag/stdin surface covers well. When no `--grader` is
named, one canonical grader of the chosen runner's required kind is added
automatically so the spec is runnable, not merely definition-only; an
explicit grader mix that still lacks the required kind is left as declared
so the save-gate validation reports it, rather than the CLI silently
rewriting it. The result is a real `evals/*.json` file — usable by
`crucible run`/`validate`/`serve` exactly like a hand-written one.

The same flag surface is exposed over MCP as `crucible_author` (see
[Agent/MCP Surface](#agentmcp-surface) below) — an agent can author and run a
new benchmark through CLI and MCP without hand-writing JSON or needing a
human to explain an undocumented step.

## Import An External Benchmark (No Shadow Format)

`crucible import <adapter> <source>` projects an externally-authored
eval/benchmark definition into a valid `EvalSpec`, run through the exact same
validate-then-save gate `crucible author` uses — the missing "import"
direction `VISION.md` names alongside export (historical work item crucible-026).
The first (and, for now, only) adapter is `promptfoo`, projecting a
[Promptfoo](https://promptfoo.dev)-style YAML eval config onto the
`prompt_benchmark` runner Crucible already owns and executes:

```sh
cargo run -p crucible -- import promptfoo path/to/promptfooconfig.yaml \
  --out evals/promptfoo-import-v0.json \
  --json
```

Total and honest, matching `crucible-core/src/adapter.rs`'s contract: every
test case in the source config is accounted for in the printed report —
either imported as a runnable task, or named in `skipped_tests` with exactly
why (more than one assertion — a Crucible task supports exactly one
`PromptExpectation`; an unsupported assertion type like `is-json`,
`javascript`, `python`, `similar`, or `llm-rubric`; an unresolved `$ref`
template; an unresolved `{{var}}` placeholder; a `vars` array — matrix
expansion is not supported). Nothing is silently dropped or silently
guessed. A config naming more than one provider or prompt template is
honored for its first entry (one Crucible spec runs one model against one
template); every other entry is named in `skipped_providers`/
`skipped_prompts`. `--model <SLUG>` overrides the OpenRouter model slug the
config's provider(s) mapped to — use it when the source names a provider
Crucible cannot map, or to point the imported spec at a different model than
the source declared. When zero test cases can be imported, the command
refuses to write anything and prints every skip reason so the operator sees
why, not just that nothing came through — see `crucible-core/src/import.rs`
for the full projection contract.

The assembled spec runs through the ordinary pipeline with no shadow format:

```sh
cargo run -p crucible -- validate evals/promptfoo-import-v0.json --json

OPENROUTER_API_KEY=... \
cargo run -p crucible -- run evals/promptfoo-import-v0.json \
  --model openrouter/auto \
  --out runs/local/promptfoo-import \
  --json

cargo run -p crucible -- runs list --benchmark <imported-id> --json
```

## Validate A Spec Before Running

Check a declared spec is an executable contract — no sibling checkout, no
trials file, no `OPENROUTER_API_KEY` required:

```sh
cargo run -p crucible -- validate evals/pr-review-key-recall-v0.json --json
```

Returns `{valid, runnable, errors, warnings}`. `errors` name a field the
runner will refuse to run over (wrong `aggregation`/`uncertainty.method`, a
declared `uncertainty.confidence` other than `0.95` — the only interval the
runner computes — or a missing grader of the kind the runner's family
actually executes). `warnings` name fields that are honestly not yet wired
(`baselines`) or informational (a `daedalus_trials` corpus path that escapes
the spec's own directory, so it only runs against a specific sibling
checkout). Exits `0` whether or not the spec is valid — the verdict is in the
body, same as `grade`/`adjudicate`; exit `1` is a genuine load error (unknown
`schema_version`, malformed JSON).

## Run Declared And Built-In Evals

Run the first declared benchmark spec:

```sh
cargo run -p crucible -- run evals/pr-review-key-recall-v0.json --json
```

The spec writes `runs/local/pr-review-key-recall-v0/run-report.json` by default.
It measures Threshold `pr-review-v0` key recall for the selected
`probe-oneshot` candidate over the frozen six-task corpus. The sibling checkout
and scorer binary still use the `daedalus` name until that repo is physically
renamed.

Run the first Crucible-owned prompt benchmark through OpenRouter:

```sh
OPENROUTER_API_KEY=... \
cargo run -p crucible -- run evals/prompt-smoke-v0.json \
  --out runs/local/prompt-smoke \
  --json
```

To send the same OpenRouter-compatible request through Mint, set an absolute API
root. The client appends the chat/completions path; keep the Mint path prefix and use
placeholder variables only:

```sh
OPENROUTER_BASE_URL="$MINT_BASE_URL/proxy/https/openrouter.ai/api/v1" \
OPENROUTER_API_KEY="$MINT_BROKER_CREDENTIAL" \
cargo run -p crucible -- run evals/prompt-smoke-v0.json --json
```

The override must use HTTPS. HTTP is allowed only for localhost, loopback/private,
link-local, 100.64.0.0/10 IP-literal, or Tailscale MagicDNS (.ts.net) test or
broker routes. It must not contain credentials, a query, or a fragment. The same
process-level override is used by the agentic judge below.

### Compare Named System-Prompt Variants

A prompt benchmark can declare named system-prompt variants inside its existing
`runner.corpus.config` object. Keep one `id`, one authored task list, and
one task corpus. Each variant has an `id` and a complete `system_prompt`:

```json
"prompt_variants": [
  {"id": "skill_off", "system_prompt": "Answer the user directly."},
  {"id": "skill_on", "system_prompt": "Use the repository skill, then answer directly."}
]
```

Run every declared variant (the first is the baseline) with `--prompt-variant all`:

```sh
cargo run -p crucible -- run evals/prompt-variant-v0.json \
  --prompt-variant all \
  --out runs/local/prompt-variant-v0 \
  --db runs/local/prompt-variant-v0.sqlite \
  --json
```

Run selected variants by repeating the flag or by passing a comma-separated list:
```sh
cargo run -p crucible -- run evals/prompt-variant-v0.json \
  --prompt-variant skill_off --prompt-variant skill_on \
  --db runs/local/prompt-variant-v0.sqlite \
  --json
```

The command writes one run row per variant under the same benchmark id and emits
baseline-vs-challenger comparisons. `runs compare --paired` over those rows uses
McNemar's test and reports `attribution: "prompt_delta"` when the persisted
system-prompt identity is the only changed axis. Do not combine `--prompt-variant` with
`--model`, `--models`, or `--env`; that would mix prompt and invocation axes.

```sh
cargo run -p crucible -- runs compare \
  --benchmark prompt-variant-v0 \
  --left <baseline-config-id> \
  --right <challenger-config-id> \
  --paired \
  --db runs/local/prompt-variant-v0.sqlite \
  --json
```

This is the first author-and-run engine slice: Crucible owns the authored prompt
benchmark, makes the live model call, grades the text with a deterministic
rubric, writes `prompt-run.json` evidence under `runs/`, and persists the run
plus prompt task rows into the SQLite ledger at
`runs/local/crucible-runs.sqlite`.

Run the deterministic tracer benchmark across real OpenRouter models with one
committed spec and no judge calls:

```sh
cargo run -p crucible -- run evals/tracer-exact-v1.json \
  --models deepseek/deepseek-v4-flash,z-ai/glm-5.2,moonshotai/kimi-k2.7-code \
  --out runs/local/tracer-exact-v1 \
  --json

cargo run -p crucible -- runs compare \
  --benchmark tracer-exact-v1 \
  --left deepseek/deepseek-v4-flash \
  --right z-ai/glm-5.2
```

Run the class-stratified discriminator battery (`tracer-exact-v2`): 60
deterministic tasks, 15 each for `code_output`, `long_context_extraction`,
`format_adherence`, and `arithmetic_logic`. It uses no judge models; code
outputs are graded by executing committed Python unit tests in a temporary
directory, format tasks by strict JSON parsing/equality, and the other classes
by exact match.

```sh
cargo run -p crucible -- run evals/tracer-exact-v2.json \
  --models deepseek/deepseek-v4-flash,z-ai/glm-5.2,moonshotai/kimi-k2.7-code,google/gemini-2.5-flash-lite \
  --out runs/local/tracer-exact-v2/full \
  --db runs/local/tracer-exact-v2/crucible-runs.sqlite \
  --json

cargo run -p crucible -- runs compare \
  --benchmark tracer-exact-v2 \
  --left deepseek/deepseek-v4-flash \
  --right google/gemini-2.5-flash-lite \
  --db runs/local/tracer-exact-v2/crucible-runs.sqlite \
  --json
```

`--model` is only a run-time override for declared `prompt_benchmark` specs; it
keeps the authored eval stable while comparing selected model slugs.
`--models` is the fan-out form for the same surface: comma-separated model slugs
run one at a time, each under its own output child directory and each persisted
as a normal run row with its own config/model identity.
For prompt benchmarks that declare per-task `class`, `runs compare` emits
`class_breakdowns` rows with per-class pass counts, deltas, paired task counts,
and McNemar noise-floor verdicts in addition to the overall comparison.

## Run An Eval In Named Operating Environments (`--env`)

An **operating environment** is the model-invocation config an eval runs *in* —
model, provider, temperature, output cap, harness, tool allowlist — factored out
of the spec into a named, on-disk `crucible.environment.v1` declaration and
reused across specs. `crucible run <spec> --env A.json --env B.json` runs the
same eval once per environment and compares them, so "run eval X in env A vs env
B" is one command. This is the operator-driven workbench loop: design an eval
once, then ask what different models/configs score on it.

```sh
cargo run -p crucible -- run evals/model-routing-v0.json \
  --env evals/environments/deepseek-v4-flash.json \
  --env evals/environments/glm-5.2.json \
  --db runs/local/crucible-runs.sqlite
```

An environment declares only the axes it overrides; every unset axis is held
from the spec. The narrow, routing-bench form is one field:

```json
{ "schema_version": "crucible.environment.v1", "id": "glm-5.2",
  "description": "Z.ai GLM 5.2, temp 0 — routing challenger.",
  "provider": "open_router", "model": "z-ai/glm-5.2", "temperature": 0 }
```

Each environment writes under an `env-<id>` child directory, persists as its own
run row with its own config identity, and the **first environment is the
baseline** — every later environment is compared against it (env A vs env B is
exactly one comparison). Because the two runs' config identities differ *only*
on the axes the environment changed, `runs compare` labels the delta
`model_delta` / `harness_delta` / `config_delta` by construction, and the same
paired-McNemar noise-floor and Kotawala resolution diagnostics apply — the
workbench refuses to call a delta real that its sample size cannot resolve. The
run prints the exact `runs compare` repro command for each pair; `--json` emits
`{ environments, comparisons }` (the full `ConfigComparison` per pair).

What an environment deliberately does **not** touch: the eval's content — system
/judge prompt, tasks, rubric, fixtures. Those are what a paired comparison holds
constant; letting an environment change them would confound the model delta with
a prompt delta. And `harness`/`tool_allowlist` are recorded *identity* (folded
into `config_id` so a cross-harness delta is attributable), not enforced
provisioning — only the `harbor_task` runner shells out to a real sandbox.

An environment refuses (does not silently drop) rather than mis-apply: a
`key_recall` spec has no model config to override, a definition-only spec has no
runner, and an axis the target runner cannot accept (an output cap for an
`agentic_judge` spec, a harness for a `harbor_task` spec) is named in the error.
`--env` requires two or more environments and is mutually exclusive with
`--model`/`--models`.

Every paired comparison (`comparison.paired` and each `class_breakdowns[].paired`)
carries a `resolution` alongside its `DeltaVerdict` — Kotawala's resolution
diagnostic (*Resolution Diagnostics for Paired LLM Evaluation*, arXiv:2605.30315),
which audited real leaderboards and found 11/40 Open LLM Leaderboard v1 pairwise
rankings and 4-6/9 MMLU-Pro adjacent-rank pairs reported as ranked differences
without the statistical power to support them at `(alpha=.05, power=.8)`.
`resolution.resolution_ratio` is `q = n / N*`: this comparison's actual paired
sample size (`common_tasks`) over `N*`, the minimum `required_n` needed to
resolve the effect it actually showed at `(alpha, power=0.8)` — `q >= 1.0` means
adequately powered for that effect, `q < 1.0` means underpowered.
`resolution.minimum_detectable_effect` (MDE) is the smallest effect size this
comparison's actual sample size *could* have resolved — the complementary
question to `q`. Both use the **correct paired-Bernoulli variance formula**
(derived from the observed discordant counts `b`/`c`), not the common
unpaired-Cohen's-h-times-`(1-rho)` shortcut Kotawala documents as wrong by
roughly 2x in the close-comparison regime. `resolution.diagnosis` reads the
combination for you: `"signal"` (a real, defensible delta), `"no_effect"`
(adequately powered and found nothing), `"underpowered"` (cannot rule out an
effect of the size observed — an `InsideNoiseFloor` verdict here means
"unknown", not "equal"), or `"no_discordance"` (the two configs agreed on
literally every shared task). This is the load-bearing distinction: an
`InsideNoiseFloor` verdict alone cannot tell you which of the last three you're
looking at — `resolution.diagnosis` can. An `EvalSpec` can also declare
`min_effect_of_interest` (the smallest delta that would change its `decision`);
`crucible validate` then warns — non-fatally — when the declared task count
cannot resolve that effect at `(alpha=0.05, power=0.8)`, using a conservative
one-sample proxy since no paired discordance data exists before a run.

Use an isolated ledger for tests or one-off proof:

```sh
cargo run -p crucible -- run evals/prompt-smoke-v0.json \
  --out runs/local/prompt-smoke \
  --db runs/local/crucible-runs.sqlite \
  --json
```

Run the agentic judge (`GraderKind::Agentic` made real, backlog 012): a live
BYOK judge model scores a candidate against a rubric, with a judge-gaming
canary — a deliberately bad candidate the judge must reject:

```sh
OPENROUTER_API_KEY=... \
cargo run -p crucible -- run evals/agentic-judge-smoke-v0.json \
  --out runs/local/agentic-judge-smoke \
  --json
```

Set OPENROUTER_BASE_URL as shown above when the agentic judge must use a
Mint-compatible route. Do not append chat/completions yourself.

If the judge rubber-stamps the canary (agrees it passes when the spec says it
must not), the run refuses outright — no evidence is written, not even
`run-report.json`. Every task carrying a known `expected_pass` (the canary is
one example) also feeds a `CalibrationRecord`: raw agreement, Cohen's κ, and
an `unlocked` flag (agreement ≥ 0.8) recorded in the evidence JSON and spelled
out in the run's notes as "Calibration UNLOCKED"/"LOCKED".

Run the first real Cerberus review-quality benchmark (backlog 015) — the
production reviewer config scored against the live Threshold arena, with
pass^k task consistency across repeated trials:

```sh
cargo run -p crucible -- run evals/cerberus-review-quality-v0.json \
  --out runs/local/cerberus-review-quality \
  --json
```

Run the Olympus production-agent capability pilots through Harbor with
`crucible.harbor_agents.pinned_opencode:PinnedOpenCode`. The adapter pins the
same OpenCode 1.17.15 release used by Olympus Sprites, and every task image is
digest-pinned. Each spec has three operator-like tasks with deterministic
reward oracles; a three-task pilot is diagnostic and must not by itself
authorize a routing change. Argus graders hold file, line, verdict, and defect
mechanism fixed while accepting semantically equivalent category and
description wording; they measure review capability, not one lexical template:

```sh
cargo run -p crucible -- run evals/vulcan-capability-v0.json \
  --out runs/local/vulcan-capability \
  --db runs/local/crucible-runs.sqlite \
  --json

cargo run -p crucible -- run evals/argus-capability-v0.json \
  --out runs/local/argus-capability \
  --db runs/local/crucible-runs.sqlite \
  --json

cargo run -p crucible -- run evals/asclepius-capability-v0.json \
  --out runs/local/asclepius-capability \
  --db runs/local/crucible-runs.sqlite \
  --json
```

Vulcan and Argus can compare the production GLM configuration against their
already-approved cheap and deep model configurations without changing task
content:

```sh
cargo run -p crucible -- run evals/argus-capability-v0.json \
  --env evals/environments/opencode-glm-5.2.json \
  --env evals/environments/opencode-deepseek-v4-flash.json \
  --env evals/environments/opencode-claude-sonnet-5.json \
  --db runs/local/crucible-runs.sqlite \
  --json
```

The first environment is the baseline. Treat the comparison as actionable only
when its paired verdict and `resolution` clear the noise floor; never promote a
model from raw reward count alone.

`pass^k` (`k` = trials per task) only reports when every selected task shares
the same trial count ≥ 2 — it Wilson-scores the fraction of tasks where *every*
trial fully matched the adjudicated key (zero missed, zero false positives).
The independence unit is the task, not the trial — the same pattern
`crucible dashboard`'s leaderboard already used for `solve_rate`. This is a
real measurement of consistency, not just of average recall: a config that is
80% correct on average but never fully correct twice in a row reports a *low*
pass^k even with a decent key-recall score.

Query the ledger:

```sh
cargo run -p crucible -- runs list \
  --benchmark prompt-smoke-v0 \
  --json

cargo run -p crucible -- runs show <RUN_ID> --json

cargo run -p crucible -- runs compare \
  --benchmark prompt-smoke-v0 \
  --left openrouter/auto \
  --right openrouter/auto \
  --json
```

`runs compare` is intentionally descriptive: latest matching run per
config/model, Wilson intervals shown, no significance claim.

`runs show --json` returns both normalized rows and durable artifacts:
`run_record` (`crucible.run_record.v1`) plus `evaluation_card`
(`crucible.evaluation_card.v1`). Use this to inspect the persisted
reproducibility card for a run without scraping `prompt-run.json`.

### Durable Attempt Ledger

Set one `CRUCIBLE_DB` path for every local runner, or pass the same `--db`
value to each command. A local deployment needs only one SQLite file and one
content-addressed artifact directory. It needs no service.

Native Harbor tasks register before provider work. Runner Exchange requests
register before adapter work. Both paths finalize failed, invalid, cancelled,
and lost attempts without adding them to quality denominators.

Query normalized attempts across runner types:

```sh
crucible ledger list --db "$CRUCIBLE_DB" \
  --benchmark <ID> --model <MODEL> --harness <HARNESS> \
  --composition <COMPOSITION> --status <STATUS> --outcome <OUTCOME> \
  --failure-class <CLASS> --quality-eligible true \
  --repo <REPOSITORY> --revision <SHA> \
  --from <RFC3339> --until <RFC3339> --json

crucible ledger show --db "$CRUCIBLE_DB" <ATTEMPT_ID> --json
```

`ledger show` returns the immutable definition, requested treatment, terminal
record, lifecycle events, and content-addressed artifact references.
Use `--judge-calibration-status unlocked` to select judge-backed attempts that
carry a measured, unlocked calibration licence.

Import an external attempt package with stable idempotency keys:

```sh
crucible ledger import \
  --manifest <MANIFEST_JSON> \
  --root <PACKAGE_ROOT> \
  --db "$CRUCIBLE_DB" \
  --json
```

Repeat the same import to verify idempotency. The second import must report
only reused attempts. Missing source artifacts require explicit manifest
reasons and remain visible in the import receipt.

**Trace (backlog 030):** an agentic-judge run also persists a
`crucible.trace.v1` artifact — the ordered `judge_call`/`verdict_parsed`/
`calibration_check` steps that produced its verdict, with per-step
timestamps and raw detail (rubric, candidate, judge output). `runs show`
lists it as an `artifact` of kind `trace` and `run_record.trace_path` (also
in `runs list`'s `trace_path` field) points straight at the file — the same
pointer discipline as `evidence_path`/`spec_path`, no separate query. Read
the file directly (or filter its `steps` for a `"fail"`/`"unknown"` `outcome`,
what `crucible_core::Trace::failure_steps()` does in Rust) to see *why* a
failed or `UNKNOWN`-verdict candidate got its verdict without re-running the
judge call. `prompt_benchmark`/`key_recall` runs do not populate a trace yet.

**Config identity, longitudinal history, and cross-axis pivots (backlog
027):** `PromptModelConfig`/`AgenticJudgeConfig` carry optional `harness`
(agent framework identity, e.g. `claude-code`/`codex`) and `tool_allowlist`
(tools available during the run) fields — set them via `crucible author
--prompt-harness <NAME> --prompt-tool <ID>` (repeatable). Both default to
absent/empty so older specs and runs keep loading and their `config_id`
strings stay byte-for-byte unchanged. `runs list --harness <NAME>` filters
by the new axis alongside `--benchmark`/`--config`/`--model`/`--since`/
`--until`. Two new queries read the ledger's growing history:

```sh
# One config/model's score history, oldest first — the longitudinal trend
# line a single config's run-over-run trajectory needs.
cargo run -p crucible -- runs history \
  --benchmark prompt-smoke-v0 \
  --config openrouter/auto \
  --json

# One benchmark's latest run per model, optionally narrowed to one harness —
# "this benchmark, this harness, across all models".
cargo run -p crucible -- runs pivot \
  --benchmark prompt-smoke-v0 \
  --harness claude-code \
  --json
```

Both are also MCP tools (`crucible_runs_history`, `crucible_runs_pivot`) and
`crucible serve` routes (`GET /api/history?benchmark=&config=`, `GET
/api/pivot?benchmark=&harness=`), reading the exact same `run_store` queries
as the CLI — no parallel query machinery.

**Backup/restore:** never copy a live SQLite file directly. Create an online
snapshot and copy every referenced content-addressed object:

```sh
crucible ledger backup \
  --db "$CRUCIBLE_DB" \
  --artifacts <ARTIFACT_ROOT> \
  --out <NEW_BACKUP_DIRECTORY> \
  --json

crucible ledger restore \
  --backup <BACKUP_DIRECTORY> \
  --db <NEW_LEDGER_PATH> \
  --artifacts <NEW_ARTIFACT_ROOT> \
  --json

crucible ledger verify \
  --db <NEW_LEDGER_PATH> \
  --artifacts <NEW_ARTIFACT_ROOT> \
  --json
```

`ledger backup` uses SQLite's online backup API. It hashes the database
snapshot and each artifact. `ledger verify` also checks foreign keys, record
digests, duplicated projections, and artifact links. `ledger restore` refuses
overlapping targets and completes the same verification before installation.

Run a Cerberus producer handoff through the same declared runner:

```sh
# from ../cerberus (sibling checkout)
target/debug/cerberus review \
  --request fixtures/requests/diff-only.json \
  --harness fixture \
  --fixture-output fixtures/harness/valid-review.txt \
  --out target/cerberus/crucible-live/artifact.json \
  --markdown target/cerberus/crucible-live/review.md \
  --execution-plan target/cerberus/crucible-live/execution_plan.json \
  --receipt-bundle target/cerberus/crucible-live/receipt-bundle.json
```

Then run a Crucible spec with `runner.corpus.source =
"cerberus_receipt_bundles"`. Each task must name `artifact`, `receipt_bundle`,
and the Harbor `tests/expected.json` scorer key. See
`crucible/tests/fixtures/specs/cerberus-receipt-fixture.json` and
`crucible/tests/fixtures/specs/cold-agent-smoke-v0.json` for two independently
authored committed shapes; keep real producer artifacts and specs under
`runs/local/`. Two things a real Cerberus producer already gets right but a
hand-authored fixture must set explicitly: `receipt_bundle.validation.status`
must be exactly `"passed"` (any other value refuses the run —
Crucible only grades trusted receipts), and `receipt_bundle.artifact_uri`
must match the spec's own `task.artifact` string (or resolve to the same
file) so Crucible can confirm the receipt actually vouches for the artifact
it is paired with. Both are the only fields `key_recall`'s
`cerberus_receipt_bundles` path validates beyond `schema_version`; this
runner (unlike `prompt_benchmark`) makes no network call, so a
hand-authored fixture spec runs fully hermetically.

```sh
cargo run -p crucible -- run --out runs/local/factory-lane --json
```

The report is written to `runs/local/factory-lane/run-report.json`.

The three concrete receipts are:

- `code-review-deterministic-floor`: Cerberus fixture vs Threshold/Daedalus
  `tests/expected.json`, scored as category-strict recall with a Wilson interval.
- `recoverable-adjudication-queue`: co-located category mismatch routed into the
  queue as a recoverable item, with a static phone panel artifact.
- `harbor-export-acceptance`: labeled queue exported to Harbor
  `adjudications.md`, `solution/findings.json`, and `tests/expected.json`.

Run one receipt when debugging:

```sh
cargo run -p crucible -- run \
  --eval recoverable-adjudication-queue \
  --out runs/local/recoverable-queue \
  --json
```

## Agent/MCP Surface

Serve the same run surface over stdio MCP:

```sh
cargo run -p crucible -- mcp
```

Call `crucible_author` to assemble a new spec without hand-writing JSON —
the same flags `crucible author` takes, minus `--interactive` (no stdin
prompt loop over JSON-RPC):

```json
{
  "out": "evals/my-eval-v0.json",
  "task_family": "prompt-smoke",
  "runner_kind": "prompt_benchmark",
  "prompt_model": "openrouter/auto",
  "prompt_system_prompt": "Answer exactly.",
  "prompt_task_id": "marker-echo",
  "prompt_task_prompt": "Reply with crucible-smoke",
  "prompt_expectation_kind": "contains",
  "prompt_expectation_value": "crucible-smoke"
}
```

Returns `{schema_version, out, written, validate}` — the same
`{valid, runnable, errors, warnings}` shape `crucible_validate` returns
nested under `validate`, plus the resolved `out` path and whether the file
was actually written. `written: false` means the assembly failed validation
and no file exists at `out`; the call still succeeds (no MCP-level error) so
an agent can inspect why the same way it inspects `crucible_validate`.

Call the `crucible_run` tool with either a declared spec:

```json
{
  "spec": "evals/pr-review-key-recall-v0.json"
}
```

Prompt benchmark example:

```json
{
  "spec": "evals/prompt-smoke-v0.json",
  "out": "runs/local/prompt-smoke-mcp"
}
```

or a built-in receipt selector:

```json
{
  "eval": "recoverable-adjudication-queue",
  "out": "runs/local/recoverable-queue"
}
```

The tool returns `content[0].text` as pretty `crucible.run_report.v1` JSON and
`structuredContent.report` as the same parsed object. It also writes
`run-report.json` under the reported output directory and stores the run in the
SQLite ledger. Use this surface when a human, agent, Threshold loop, or MCP
client needs to invoke evals directly.

Local browser workbench:

```sh
cargo run -p crucible -- serve \
  --db runs/local/crucible-runs.sqlite \
  --specs evals \
  --port 4174
```

`crucible serve` binds `127.0.0.1`. Reading the run ledger, launching runs, and
now applying adjudication labels (crucible-031) all require a bearer token: set
`CRUCIBLE_SERVE_TOKEN` and send `Authorization: Bearer <token>`, or those
routes 401. The read-only spec library (`GET /` and `GET /api/specs`) stays
open. Still expose this only through the private Bastion/Sanctum layer or
another authenticated local proxy — the bearer token is a same-machine
courtesy gate, not a substitute for network isolation.

Query tools:

- `crucible_author`: assemble a valid `EvalSpec` from flags — `key_recall` or
  `prompt_benchmark` — the same computation `crucible author` (non-interactive
  flag path) performs, writes and all. Runs the exact same validate-then-save
  gate `crucible_validate` performs before writing; an invalid assembly
  reports `written: false` and `validate.valid: false` with no file left at
  `out`, the same shape `crucible_validate` returns rather than an MCP error.
  `--interactive` has no MCP equivalent (no stdin prompt loop over JSON-RPC);
  use flags for both the CLI and MCP paths.
- `crucible_validate`: check a declared spec's `{valid, runnable, errors,
  warnings}` before spending a `crucible_run` call on it — call this first.
- `crucible_grade`: score a Cerberus artifact against a Daedalus answer key —
  the same computation `crucible grade --json` emits.
- `crucible_adjudicate`: grade an artifact and build the adjudication queue,
  optionally applying labels from an `--apply`-shaped JSON array — the same
  computation `crucible adjudicate --json` emits. Use this to drive a headless
  labeling loop mid-agent-run instead of `adjudication-panel --serve`.
- `crucible_export`: turn a labeled judgment queue into the Daedalus
  key-extension artifacts (`adjudications.md`, and `solution/findings.json`/
  `tests/expected.json` when `key`/`expected` are given) — the same
  computation `crucible export` performs, writes and all.
- `crucible_runs_list`: list stored run rows, optionally filtered by
  benchmark, config id, model slug, or creation date.
- `crucible_runs_show`: fetch one run by run id with artifact pointers and
  indexed prompt task rows.
- `crucible_runs_compare`: compare the latest stored runs for two config ids
  or model slugs under one benchmark — pairs on shared prompt-task fixtures
  (McNemar) when both runs indexed the same task ids, falls back to an
  unpaired descriptive delta otherwise.

## Headless Eval Loop

Adapt a review artifact:

```sh
cargo run -p crucible -- adapt crucible/tests/fixtures/cerberus-artifact.json --json
```

Grade it against a scorer key:

```sh
cargo run -p crucible -- grade \
  --artifact crucible/tests/fixtures/cerberus-artifact.json \
  --key crucible/tests/fixtures/expected-defects.json \
  --json
```

Build the adjudication queue:

```sh
cargo run -p crucible -- adjudicate \
  --artifact crucible/tests/fixtures/cerberus-artifact.json \
  --key crucible/tests/fixtures/key-colocated-other-category.json \
  --json
```

Apply labels and export Harbor artifacts:

```sh
mkdir -p runs/local

cargo run -p crucible -- adjudicate \
  --artifact crucible/tests/fixtures/cerberus-artifact.json \
  --key crucible/tests/fixtures/key-colocated-other-category.json \
  --apply crucible/tests/fixtures/labels-keep-f1.json \
  --json > runs/local/labeled-queue.json

cargo run -p crucible -- export \
  --labels runs/local/labeled-queue.json \
  --out runs/local/harbor-export \
  --arena pr-review-v0 \
  --task py-file-cache \
  --base-version 0.2.0 \
  --date 2026-07-01 \
  --key crucible/tests/fixtures/key.json \
  --expected crucible/tests/fixtures/expected-defects.json
```

## Human Queue Surface

Render a static phone-first panel from an existing queue artifact:

```sh
cargo run -p crucible -- adjudication-panel \
  --queue crucible/tests/fixtures/export-queue.json \
  --out runs/local/adjudication-panel
```

Open `runs/local/adjudication-panel/index.html` to inspect the queue.

Or serve the panel with real writeback (backlog 005/012): a small local HTTP
server, no framework, that actually persists a Keep/Nit/Wrong/Noise tap:

```sh
cargo run -p crucible -- adjudication-panel \
  --queue crucible/tests/fixtures/export-queue.json \
  --out runs/local/adjudication-panel \
  --serve --port 4173
```

Open `http://127.0.0.1:4173/` and tap a verdict; each tap `POST`s to
`/label`, mints a `Label` through the same `apply_label` path `--apply` uses,
and persists the accumulated labels to `runs/local/adjudication-panel/labels.json`
(override with `--labels`) as a `crucible.label.v1` JSON array — the exact
shape `crucible adjudicate --apply <that file>` reads back, so a served
session re-enters the headless loop with zero conversion. Resumable: restart
`--serve` against the same `--labels` path and prior work is still there.

Live writeback is also mounted directly inside `crucible serve` (crucible-031)
— no separate `--serve` process required. `GET /adjudication/panel/<run_id>`
(bearer-protected, same as every other run-reading route) renders the live
panel for any run whose ledger row carries a real `queue.json` artifact, with
verdict taps posting to that run's own `POST
/adjudication/panel/<run_id>/label` route. It mints and persists through the
identical `apply_label` path and `crucible.label.v1` shape the standalone
`--serve` loop uses — `labels.json` sibling to the run's `queue.json` — so
`crucible adjudicate --apply` reads either one back the same way. `GET
/api/adjudication` lists which runs have a panel to open.

## Dashboard

```sh
cargo run -p crucible -- dashboard \
  --arenas ../daedalus/arenas \
  --runs ../daedalus/runs \
  --out runs/local/dashboard
```

Use the dashboard for read-side Threshold/Daedalus run evidence. It reports
bootstrap reward intervals, Wilson solve-rate intervals, and noise-floor
verdicts.

## Gate

Before claiming done:

```sh
./scripts/check.sh
```

Report the exact eval command, score, interval, output artifact path, gate
result, and any residual unverified path.
