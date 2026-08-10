# ADR 0002 — Use one durable eval ledger

Status: ACCEPTED (operator decision, 2026-08-10)
Deciders: operator, Crucible maintainer
Evidence: Powder card `crucible-durable-eval-ledger`; August 2026 pilot import and restore drill.

## Context

Crucible stored ordinary run summaries in SQLite. Native Harbor trials and direct OMP runs also left evidence in separate output directories.

This split made cross-run questions expensive. It also lost failed attempts when setup stopped before a final report.

A dashboard would add another read model and deployment surface. The required foundation is durable storage, stable identity, and complete records.

## Decision

Use one configured SQLite ledger and one content-addressed artifact directory as the authoritative local eval record.

Every attempt has these records:

- an immutable eval definition;
- an immutable requested treatment;
- a registered attempt identity and idempotency key;
- one terminal outcome;
- lifecycle events;
- immutable artifact references.

Native Harbor and Runner Exchange register attempts before provider work. They finalize infrastructure and harness failures without adding them to quality denominators.

Existing report persistence writes to the normalized ledger. External runs enter through an idempotent import manifest.

Legacy run-summary and Harbor census tables remain compatibility projections for existing readers. They do not own attempt identity or terminal outcomes.

The public query surface filters attempts by eval, task, model, harness, composition, status, outcome, failure, repository, revision, time, and cost.

Judge-backed attempts carry measured calibration status. Locked or missing calibration remains visible and untrusted.

Backups use SQLite's online backup API and include every referenced artifact. Restore rejects overlapping paths and verifies hashes, record digests, duplicated projections, foreign keys, and artifact links before installation.

Do not add a dashboard or a second database. Add one only after a concrete query cannot use this ledger.

## Failure modes to reject

- Do not call static history or dashboard metrics an eval. They produce no fresh output.
- Do not drop failed, invalid, cancelled, lost, infrastructure, or harness attempts.
- Do not include non-quality outcomes in capability denominators.
- Do not store an artifact path without copying and hashing its bytes.
- Do not use compatibility tables as a second attempt authority.
- Do not confuse missing judge calibration with a model failure.
- Do not delete source evidence unless a verified backup contains every referenced object.

## Consequences

- Failed, invalid, cancelled, and lost attempts remain auditable.
- Artifact URIs survive source-directory deletion.
- A repeated import reuses records instead of duplicating trials.
- One ledger supports model, harness, repository, and time comparisons.
- Operators must configure one shared database path for all producers.
- Legacy evidence gaps remain explicit. Import does not invent missing artifacts or timestamps.
