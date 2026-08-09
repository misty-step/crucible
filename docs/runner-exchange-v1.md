# Runner Exchange v1

Status: core envelope, bounded stdio process transport, durable SQLite receipts,
and the explicit Harbor trial projection are implemented. The live Harbor
runner path is unchanged.
Bench uses this boundary to ingest its staged Harbor census without changing Crucible's generic Harbor runner.

`crucible.runner_exchange_request.v1` and
`crucible.runner_exchange_result.v1` are the language-neutral artifact waist
described by [VISION.md](../VISION.md). They let an external runner report a
real candidate execution without adding that framework to `RunnerKind` or
teaching Crucible sibling-repository policy.

The Rust contract lives in `crucible_core::runner_exchange`. Equivalent JSON
fixtures for a Harbor-like coding agent and an unrelated raw-model adapter live
under `crucible-core/tests/fixtures/runner-exchange/`.

## Request

The request binds:

- exchange, task, adapter, candidate, harness, optional model, prompt, toolset,
  and reasoning identities;
- declared adapter capabilities;
- a content-addressed workspace/input snapshot;
- relative filesystem roots, explicit deny/anonymous/allowlist network authority, and
  credential **references** (`ref:<broker-path>`), never credential values;
- timeout, output, CPU, memory, and storage limits;
- repository, revision, and invocation provenance;
- evidence, transcript, usage, cost, and response-model requirements; and
- an open `adapter_payload` for runner-specific declarations.

All paths are portable and relative to the exchange root, and every input path
must fall under a declared filesystem root. The envelope grants no ambient
authority: a future transport must enforce exactly the declared limits and
must refuse when it cannot.

## Result

The result echoes the exchange, adapter, and candidate identity exactly. Its
terminal `status` is one of:

- `success`;
- `refused`;
- `timeout`;
- `malformed_output`; or
- `execution_error`.

Only `success` may claim a primary output, and every primary output must have a
relative, content-addressed evidence reference. Every non-success carries a
structured `{code, message, retryable, detail}` error instead of requiring a
caller to classify prose. Failure evidence is allowed but not confused with
the evidence required to trust a successful result.

Usage may carry input, output, and cache tokens, model cost, and latency. Cost
is optional in the base shape because a deterministic control can legitimately
have none; a request that needs cost for its decision sets `require_cost=true`,
which makes unknown cost a conformance failure while preserving explicit zero.
The same rule applies to actual response-model identity.


## Process transport

The production process boundary is:

    crucible runner-exchange execute --root <exchange-root> --db <ledger.sqlite> < request.json

The request is the only stdin message. The executable and argument vector stay
inside `adapter_payload` (`executable` plus `args`, or a `command` string/array)
and are never interpreted through a shell. The driver accepts only this authority
matrix:

| Request authority | Local driver behavior |
| --- | --- |
| `network: "deny"` | Supported on macOS through an OS sandbox profile that denies network operations. |
| `network: "anonymous"` | Refused before spawn. The local driver has no anonymous-network execution mode. |
| `network: "allowlist"` | Refused before spawn. Host-name allowlists need a broker the local driver does not own. |
| Credential references | Refused before spawn. The local driver never resolves or injects credentials. |
| Filesystem roots exactly `input.workspace` | Supported. The workspace is the only writable root; symlinks are refused. The sandbox imports the OS runtime policy and denies user/config credential trees. |
| Any other filesystem roots | Refused before spawn. |

The driver clears the child environment and creates workspace-local HOME,
USERPROFILE, XDG, TMP, AWS, Docker, and Kubernetes paths. The workspace must
not contain a pre-existing `.crucible` directory. It verifies the streamed
`crucible.runner-input.v1` manifest before it creates driver state.

The driver opens the selected executable without following its final symlink,
hashes and copies those bytes into a mode-`0500`, driver-owned temporary
directory outside the workspace, rehashes the copy, and executes only that
snapshot. The directory stays alive for the child lifetime and is removed
afterward. The macOS sandbox grants that snapshot read/execute authority but
not write authority, and denies process forks and network operations. Thus,
local adapters must be single-process executables. A missing sandbox backend
causes a refusal.

`cpu_millicores` defines a cumulative CPU-time budget for the invocation:
`timeout_ms * cpu_millicores / 1000`. It is not an instantaneous scheduler
rate. A kernel CPU-time ceiling backs a process monitor, and final `wait4`
resource usage prevents a short-lived process from escaping the CPU or peak-RSS
check. Wall time, output size, process RSS, and aggregate workspace storage have
bounded monitors; per-file output has a kernel size limit. The driver uses
deadline-bounded pipe collection. It emits one JSON result envelope for an invalid
request or malformed stdin. Child JSON is validated against the request before
success. A non-zero exit, timeout, missing evidence, or digest mismatch becomes
an explicit failure status.

Every successful invocation writes a JSON transcript with UTF-8 display fields
and base64 byte fields. Before success, the driver opens each declared evidence
file without following its final symlink. It copies the verified bytes into a
read-only, content-addressed `.crucible/evidence/` snapshot and rewrites the
result to those sealed paths. The driver adds measured process timing, exit
code, requested and served model fields, and a transcript reference. Failed
invocations return a structured result and remove partial `.crucible` state;
they do not claim retained transcript evidence. Callers must provide a fresh
workspace for each trial.

Before stdout is emitted, the CLI stores the exact request and final typed
result in the existing Crucible SQLite ledger. `--db` wins over
`CRUCIBLE_DB`, which wins over `runs/local/crucible-runs.sqlite`. The
`runner_exchange_records` table keeps queryable invocation, exchange, task,
adapter, candidate, status, error, and timing columns plus lossless request and
result JSON. A ledger write failure exits non-zero and emits no result
envelope, so an unrecorded execution cannot masquerade as a durable receipt.

`crucible_core::harbor_task_result_to_exchange` is the explicit Harbor adapter.
It projects a completed Harbor receipt only when `trial.task_name` equals the
request `task_id`. It does not add a `RunnerKind` or claim that the live
`harbor_task` runner emits exchange results.

## Controlled census comparison

The controlled census accepts a trusted, complete cell with exactly three terminal quality receipts. Both `success` and `quality_failure` are valid quality outcomes; `reliability_failure`, malformed receipts, and incomplete cells remain ineligible. Raw and enriched cells pair only when they contain the same three task IDs. The comparison reports exact descriptive raw-versus-enriched point deltas, declares `target_delta: 1.0`, and sets each pair's `meets_target` when its absolute delta reaches that target. Resolution and noise-floor labels remain descriptive and underpowered; the output never declares a winner.

## Compatibility and validation

The v1 reader rejects a different or missing `schema_version`. Additive unknown
top-level fields round-trip through `extra`, and runner-owned payloads round-trip
through `adapter_payload`; neither is interpreted as Crucible policy.

Deterministic conformance validation refuses:

- blank, contradictory, or changed adapter/candidate identity;
- a direct-model candidate without model identity or a deterministic candidate
  claiming model/prompt/reasoning identity;
- absolute, parent-traversing, or non-portable input, authority, output, or
  evidence paths;
- embedded credential values in place of `ref:` names, URL-shaped network
  allowlist entries, contradictory network declarations, and zero limits;
- invalid revision/digest provenance, malformed RFC 3339 runtime timestamps,
  or a finish time before its start;
- success without output, content-addressed primary evidence, required evidence
  kinds, usage, cost, or response-model identity; and
- non-success without a structured error, or one that claims success output.

The conformance suite covers success, refusal, timeout, malformed output,
execution error, additive fields, major-version mismatch, identity
contradiction, path confinement, invalid limits/usage, and both example
adapters.

## Boundary still owned by Harbor

The exchange driver does not reimplement Harbor or Docker. Harbor remains the
authority for container provisioning and task-specific verifier behavior;
`harbor_task` runs keep their existing execution path. The adapter projects a
completed Harbor trial at the exchange boundary when a caller already has the
trial receipt and content-addressed evidence.
