---
title: "ADR 0020: Native GitHub Checks API, Interactive Check Run Actions, and Unified CI Status Gating"
description: Defines native head_sha-pinned Fabrica Check Runs, GitHub App checks and statuses permission rollout with GH_TOKEN fallback, bounded inline annotations, ADR 0016 marker complementarity, deferred webhook Check Run actions, and ETag-preserving unified Check Run plus Commit Status CI gating
author: Tim Park
ms.date: 2026-12-16
ms.topic: concept
subsystems:
  - agent
  - config
  - tools
keywords:
  - adr
  - checks api
  - check runs
  - commit statuses
  - ci gating
  - annotations
  - github app
  - requested_action
estimated_reading_time: 14
---

## Decision summary

* Status: Accepted (2026-12-15); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (extends `.fabrica/config.yml` `checks` configuration with `checks.github_check_runs` and `checks.include_commit_statuses`, publishes native `head_sha`-pinned `fabrica/*` Check Runs across Stages 3–6 while excluding `fabrica/*` from internal remote-CI gating, and unifies Stage 1/4/5b/6 CI gating across Check Runs and legacy Commit Statuses), [ADR 0003](./0003-stage-prompts-contracts-observability.md) (adds `check_run.published`, `check_run.publish_failed`, and `ci.statuses_permission_missing` NDJSON events, adds `check_kind` to `ci.check.completed` while omitting synthetic commit-status durations, and allows compact PR `## Validation` rendering when Check Runs are active), [ADR 0006](./0006-github-app-agent-identities.md) (adds `checks: write` and `statuses: read` to newly provisioned per-agent write GitHub App manifests and `statuses: read` to the shared read-only App manifest while keeping baseline installation validation non-breaking under `mode: auto`), and [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) (publishes `fabrica/test-validity` Check Runs with bounded inline `output.annotations` alongside the canonical `fabrica:test-validity` PR-body marker); amended 2026-12-15 to align fatal `checks.github_check_runs.mode: enforce` permission failures in `fabrica run` preflight and `fabrica doctor` with [ADR 0013](./0013-runner-process-lifecycle-singleton-locking-and-supervision.md) (exit `1`); amended 2026-12-17 by [ADR 0026](./0026-concurrent-agent-execution-and-deterministic-reconciliation.md).
* Subsystems: `agent`, `config`, `tools`
* **Four canonical `fabrica/*` `head_sha`-pinned Check Runs (with mandatory self-exclusion):** When running as a GitHub App with `checks: write`, runners publish four native Check Runs pinned to the pushed commit SHA: `fabrica/local-check` (author App, Stages 3/5), `fabrica/test-validity` (author App, Stages 3/5 when [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) `mode != off`), `fabrica/peer-review` (peer reviewer App, Stage 4, preserving separation of duties), and `fabrica/human-merge-gate` (author App, Stages 3/5/6, reusing `evaluate_human_merge_gate` to emit `skipped` on clear PRs and `action_required` → `success` on human-gated PRs once exact-head approval is verified—including before manual-merge handoff for workflow changes—so it can be required in Repository Rulesets). All `fabrica/*` Check Runs are strictly excluded from Fabrica's own remote-CI gating, Stage 5b `origin/<default>` attribution, and `ci.check.completed` telemetry so factory gates never deadlock `review.wait_for_ci` or trigger `ci_failure_unknown` escalations.
* **Non-breaking permission rollout (`checks.github_check_runs.mode: auto` default):** Newly provisioned write agent Apps (`fabrica pool provision`) request `checks: write` and `statuses: read`, and the shared read-only App adds `statuses: read`. Existing App installations without `checks: write` and `GH_TOKEN` machine-user accounts (which GitHub bars from writing Check Runs) degrade gracefully under `mode: auto` with explicit `WARN` diagnostics in `fabrica doctor` and `fabrica pool status`; repositories wiring `fabrica/*` checks into branch protection can opt into `mode: enforce` (fail-fast exit code `1` when `checks: write` is absent).
* **Bounded inline annotations, never replacing threaded PR reviews:** `output.annotations` is prioritized (`failure` > `warning` > `notice`), scrubbed through `SecretRedactor`, capped by `checks.github_check_runs.max_annotations` (default `50`, ceiling `100`), chunked at `<= 50` annotations per `POST`/`PATCH` request, and reconciled against persisted Check Run annotations on `PATCH` retries so GitHub's append-only `PATCH` semantics never duplicate diagnostics or exceed `max_annotations`. Structured diagnostics come from [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) test-validity violations and deterministic `checks.local_command` parsers (GitHub Actions workflow commands and PR-diff-scoped `path:line` compiler/linter lines). Stage 4 peer review findings remain on threaded Pull Request Reviews (`POST /pulls/{pr}/reviews`).
* **Complementing (not replacing) [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) markers:** Because Check Runs are commit-scoped (not cross-commit PR/Issue-scoped) and unavailable to `GH_TOKEN` actors, all ten [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) HTML comment markers remain authoritative. Check Runs complement `## Validation`, `fabrica:test-validity`, and `fabrica:review-claim` with native UI and carry deterministic `external_id` keys linked to `issue_trace_id`.
* **Interactive Check Run actions (`requested_action`) deferred to webhooks (`#227`):** GitHub delivers Check Run action button clicks exclusively via GitHub App Webhooks (`check_run` `requested_action`), with no polling API. Runners MUST NOT emit `actions: [...]` while `hook_attributes.active == false`. Issue-scoped [ADR 0011](./0011-automated-issue-decomposition.md) decomposition approval is permanently excluded from Check Run actions; when `#227` enables webhooks, `approve_merge` and `retry_stage` actions MUST enforce HMAC verification, [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) Tier 2 `is_authorized_human(sender)`, exact `head_sha` freshness, and durable audit comments.
* **Unified CI status gating via ETag-cached Combined REST:** `fabrica-github` reads both `GET /repos/{owner}/{repo}/commits/{ref}/check-runs?per_page=100` and `GET /repos/{owner}/{repo}/commits/{ref}/status?per_page=100` (controlled by `checks.include_commit_statuses: true`), preserving `304 Not Modified` conditional polling efficiency, default-branch ref symmetry for Stage 5b attribution, and isolated `403` fallback for pre-upgrade Apps lacking `statuses: read`. Legacy Commit Statuses (`pending`, `success`, `failure`, `error`) map into an additive `CheckRunInfo` (`kind: CiCheckKind::CommitStatus`), deduplicate by `(kind, lower_name)`, supply redacted `description`/`target_url` context to Stage 5b `ci_fix`, escalate cleanly without consuming `ci_fix_attempts` when an infra-flake lacks a GitHub Actions `run_id`, and omit synthetic `0ms` durations from [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) `execution_baselines`.

## Context

Fabrica already provisions per-agent private GitHub Apps via `fabrica pool` ([ADR 0006](./0006-github-app-agent-identities.md)), which are the exact GitHub actor type authorized to publish native Check Runs (`POST /repos/{owner}/{repo}/check-runs`). On `main`, however, `build_agent_app_manifest` in `crates/fabrica-core/src/pool.rs` requests only `metadata: read`, `contents: write`, `issues: write`, `pull_requests: write`, and `actions: write`—omitting both `checks` and `statuses`—while `build_read_only_app_manifest` requests `checks: read` without `statuses: read`.

That omission produces four concrete operational limitations across adopting repositories:

1. **Static Markdown validation instead of native Checks UI:** Pre-push `checks.local_command` results and planned [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) test-validity evidence live only as static Markdown inside the PR description (`## Validation`), without GitHub's native per-commit Checks tab, summary badges, or inline diff annotations.
2. **Client-side-only factory gates:** `checks.local_command`, `checks.test_validity`, Stage 4 peer review progress, and Stage 6 `merge.require_human_paths` are enforced solely inside `fabrica-agent` rather than surfacing `head_sha`-pinned Check Runs that Repository Rulesets or Branch Protection (`#228`) can enforce server-side.
3. **Timeline noise without native status visibility:** Stage 4 claims (`<!-- fabrica:review-claim ... -->`), retry attempts (`<!-- fabrica:attempt ... -->`), and Stage 6 human merge handoffs appear primarily in PR conversation comments while the PR Checks box shows no Fabrica gate status.
4. **Silent blindness to legacy Commit Statuses:** `GhClient::get_check_runs_info` in `crates/fabrica-github/src/gh.rs` queries only `GET /repos/{owner}/{repo}/commits/{ref}/check-runs?per_page=100`. Downstream repositories running third-party CI or quality tools that still emit legacy Commit Statuses (`POST /repos/{owner}/{repo}/statuses/{sha}`—including Jenkins, CircleCI, Buildkite, Codecov, and deployment previews such as Vercel/Netlify) have their `pending`, `failure`, and `error` statuses silently ignored by Stage 1 Tier 2 (`review.wait_for_ci`), Stage 5b CI convergence, and Stage 6 merge readiness.

This ADR resolves all six design questions in `#224` while coordinating with [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) (which settled `#221`'s HTML comment marker trust model) and scoping the `Accepted` slice to capabilities immediately consumable without waiting for GitHub App Webhooks (`#227`) or Repository Rulesets (`#228`).

## Decisions

### 1. Canonical `fabrica/*` Check Run catalog, lifecycle, and self-exclusion

#### Check Run catalog

All Fabrica-published Check Runs live under the reserved `fabrica/` prefix and are pinned strictly to a 40-character remote commit SHA (`head_sha`):

| Check Run name             | Owning App identity  | Lifecycle stages              | Status & conclusion mapping                                                                                                       | Ruleset / Branch Protection role                                                                                               |
|----------------------------|----------------------|-------------------------------|-----------------------------------------------------------------------------------------------------------------------------------|--------------------------------------------------------------------------------------------------------------------------------|
| `fabrica/local-check`      | Author agent App     | Stages 3, 5a, 5b, 5c (pushed) | `completed` -> `success` (gate passed), `skipped` (`checks.local_command: null`), or `failure` (escalated failing branch)         | Optional required check confirming pre-push local gate ran on `head_sha`                                                       |
| `fabrica/test-validity`    | Author agent App     | Stages 3, 5a, 5b, 5c (pushed) | `completed` -> `success` (`passed`), `skipped` (`exempt`), `neutral` (`advisory` violation), `failure` (`enforce` violation)      | Optional required check enforcing [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) evidence on `head_sha` |
| `fabrica/peer-review`      | Peer reviewer App(s) | Stage 4 (`review`)            | `in_progress` (on Stage 4 claim) -> `completed` with `success` (`APPROVE`), `failure` (`REQUEST_CHANGES`), `cancelled` (aborted)  | Visibility & single-reviewer check; native PR Reviews remain authoritative for multi-approval                                  |
| `fabrica/human-merge-gate` | Author agent App     | Stages 3, 5, 6 (pushed)       | `completed` -> `skipped` (gate clear), `action_required` (awaiting human), `success` (exact-head human approval verified)         | Directly usable as a required check in Repository Rulesets (`#228`) without hanging clear PRs                                  |

#### Platform invariants and ownership rules

1. **Post-push publication only (`head_sha` existence):** GitHub rejects `POST /repos/{owner}/{repo}/check-runs` with HTTP `422 Unprocessable Entity` if `head_sha` does not yet exist on the remote repository. Author-owned Check Runs (`fabrica/local-check`, `fabrica/test-validity`, `fabrica/human-merge-gate`) MUST therefore be published **immediately after `git push` succeeds** in Stages 3, 5a, 5b, and 5c (never before push). Pre-push local fix iterations (`limits.max_local_fix_attempts`) remain local to the worktree and do not push broken commits solely to publish failed Check Runs.
2. **Strict per-App ownership and separation of duties:** GitHub scopes Check Suites per `(head_sha, app_id)` and permits only the creating GitHub App to `PATCH` a Check Run.
   * The authoring agent App MUST NEVER publish `fabrica/peer-review`; preserving per-role identity boundaries ([ADR 0002](./0002-issue-agent-lifecycle.md), [ADR 0006](./0006-github-app-agent-identities.md)) prevents an authoring agent from forging its own peer-review pass.
   * Each peer reviewer App publishes and updates its own `fabrica/peer-review` Check Run (`in_progress` upon winning the Stage 4 claim, updated to `completed` upon submitting its `commit_id`-pinned review, or `cancelled` if the PR head advances before submission or Stage 4 fails terminally).
   * When `review.required_approvals == 2`, each distinct peer reviewer App creates its own `fabrica/peer-review` Check Run under its own App identity (visible side-by-side in the Checks tab). Native GitHub Pull Request Reviews (`required_approving_review_count`) remain the authoritative server-side multi-approval gate because unpinned Check Run rulesets cannot count distinct reviewing Apps.
3. **Shared `evaluate_human_merge_gate` predicate, Stage 6 live-label reconciliation, and manual-merge handoff on `fabrica/human-merge-gate`:**
   * **Reuse `evaluate_human_merge_gate`:** Every `fabrica/human-merge-gate` evaluation MUST call the existing `evaluate_human_merge_gate` predicate (`crates/fabrica-core/src/completion.rs`), which triggers when any changed file matches `merge.require_human_paths` **or** when either the PR **or** its linked issue carries the `require-human-merge` label ([ADR 0002](./0002-issue-agent-lifecycle.md)). Publishing `fabrica/human-merge-gate` on every Stage 3/5 push (`skipped` when `requires_human_merge == false`, `action_required` when `requires_human_merge == true`) ensures repositories that list `fabrica/human-merge-gate` as a required check never hang routine clear PRs in "Expected — Waiting for status".
   * **Reconcile live PR and linked-issue labels at Stage 6:** Because labels on the PR or its linked issue can be added or removed after the last push, Stage 6 MUST re-evaluate `evaluate_human_merge_gate` against live PR labels and live linked-issue labels (`get_issue_uncached`) before merging or handing off, and reconcile `fabrica/human-merge-gate` on `head_sha` via `PATCH`: adding `require-human-merge` post-push transitions a previously `skipped` check to `action_required` (or `success` if already approved at `head_sha`), while removing a label-only `require-human-merge` from both the PR and linked issue (with no matching `merge.require_human_paths`) transitions `action_required` to `skipped`.
   * **Transition to `success` on verified exact-head approval — including workflow manual-merge fallbacks:** Human approval satisfies the merge gate independently of whether the agent App has permission to execute the merge. Once `resolve_authorized_human_merge_approver` verifies an authorized human `APPROVED` review pinned to the exact `head_sha`, the runner MUST `PATCH` `fabrica/human-merge-gate` to `conclusion: "success"` (recording the approver login in `output.summary`) **before** attempting `merge_pull_request` or handing off manual merge to a human—including when `touches_github_workflows` is `true` or when `merge_pull_request` falls back on `is_missing_workflows_permission_error` ([ADR 0002](./0002-issue-agent-lifecycle.md) amendment 2026-12-12). In those manual-merge handoff paths, `output.summary` notes that human approval passed and manual merge is required due to `.github/workflows/**` / missing `workflows` permission, and the runner MUST NOT leave or revert `fabrica/human-merge-gate` at `action_required` (so required-check branch protection never blocks the authorized human from clicking Merge).
4. **Idempotent upsert on `(app_id, name, head_sha)`:** Before issuing `POST /repos/{owner}/{repo}/check-runs`, the runner checks for an existing Check Run on `head_sha` with matching `name` owned by its own App (or tracks the `check_run_id` returned from the Stage 4 `in_progress` creation) and uses `PATCH /repos/{owner}/{repo}/check-runs/{check_run_id}` when updating an in-progress or previously posted gate on the same commit SHA, preventing duplicate Check Run entries across crash retries or Stage 6 state transitions. Because GitHub's `PATCH` endpoint **appends** `output.annotations` rather than replacing them, status/summary-only updates MUST omit `output.annotations`, and any `PATCH` supplying annotations MUST follow Section 3's append-only annotation reconciliation procedure.

#### Mandatory `fabrica/*` self-exclusion from internal CI gating

Fabrica's own Check Runs MUST NOT feed back into Fabrica's own remote-CI state machine. Specifically:

* Introduce `is_fabrica_managed_check(check: &CheckRunInfo) -> bool` in `crates/fabrica-core::convergence`, returning `true` when `check.kind == CiCheckKind::CheckRun` and `check.name.trim().to_ascii_lowercase().starts_with("fabrica/")`.
* Introduce `filter_external_ci_checks(checks: &[CheckRunInfo]) -> Vec<&CheckRunInfo>` (or filter inside `summarize_check_runs` / CI watchers) and apply it uniformly across:
  1. Stage 1 Tier 2 (`review.wait_for_ci`) and Stage 4 freshness checks—otherwise `fabrica/human-merge-gate: action_required` or a peer's `fabrica/peer-review: in_progress` would mark PR CI as failing or pending forever.
  2. Stage 5b `watch_pr_ci_until_terminal` and `classify_ci_failure`—otherwise `fabrica/peer-review: failure` (from `REQUEST_CHANGES`) or `fabrica/local-check` (which never runs on merged `origin/<default>` commits) would be classified as `CiFailureClass::Unknown` and escalate falsely.
  3. Stage 6 CI readiness check and `ci.check.completed` / `METRIC_CI_CHECK_DURATION_MS` telemetry—Fabrica gates already emit dedicated lifecycle events (`command.completed`, `test_validity.completed`, `review.submitted`, `pr.handoff_human_merge`), so counting them as remote CI checks would double-count and distort [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) CI baselines.
* GitHub's own Branch Protection and Repository Rulesets continue evaluating `fabrica/*` Check Runs normally server-side.

### 2. Permissions rollout, capability detection, and graceful fallback

#### GitHub App manifest updates ([ADR 0006](./0006-github-app-agent-identities.md) amendment)

* **Newly provisioned per-agent write Apps (`build_agent_app_manifest` in `crates/fabrica-core/src/pool.rs`):** Add `"checks": "write"` (which also grants reading third-party Check Runs on private repositories) and `"statuses": "read"` (for reading legacy Commit Statuses on private repositories) alongside existing `metadata: read`, `contents: write`, `issues: write`, `pull_requests: write`, and `actions: write`.
* **Shared read-only context App (`build_read_only_app_manifest` and `ALLOWED_READ_ONLY_APP_PERMISSIONS` in `crates/fabrica-core/src/diagnostics.rs`):** Add `"statuses": "read"` alongside existing `checks: read`, keeping the shared App strictly read-only.
* **Non-breaking baseline permission check:** `REQUIRED_AGENT_APP_WRITE_PERMISSIONS` (`contents`, `issues`, `pull_requests`, `actions`) remains the baseline requirement when `checks.github_check_runs.mode != enforce` so existing pools do not fail startup immediately upon upgrading `fabrica`.

#### Capability modes and fallback matrix

| `checks.github_check_runs.mode` | GitHub App with `checks: write`                                  | GitHub App without `checks: write` (pre-upgrade)                                                                                          | `GH_TOKEN` machine user                                                                                               |
|---------------------------------|------------------------------------------------------------------|-------------------------------------------------------------------------------------------------------------------------------------------|-----------------------------------------------------------------------------------------------------------------------|
| `off`                           | Disabled; no Checks API writes; `fabrica doctor` skips check     | Disabled; no Checks API writes; `fabrica doctor` skips check                                                                              | Disabled; no Checks API writes; `fabrica doctor` skips check                                                          |
| `auto` *(default)*              | **Active:** publishes all applicable `fabrica/*` Check Runs      | **Graceful fallback:** `fabrica doctor` & `fabrica pool status` report `WARN` with App permissions upgrade URL; PR body/markers unchanged | **Graceful fallback:** `fabrica doctor` reports `WARN` (Checks API requires GitHub App); PR body/markers unchanged    |
| `enforce`                       | **Active:** publishes Check Runs; publish failures fail/escalate | **Fail fast (exit `1`):** `fabrica doctor` & startup fail until `checks: write` is granted and accepted on the repository installation    | **Fail fast (exit `1`):** `fabrica doctor` & startup reject `GH_TOKEN` when `checks.github_check_runs.mode: enforce`  |

#### Startup detection and runtime failure behavior

* At startup, `AgentAppTokenProvider` already inspects `installation.permissions` returned by `GET /repos/{owner}/{repo}/installation` (`crates/fabrica-github/src/app.rs`). It exposes `AgentAppCapabilities { checks_write: bool, statuses_read: bool }` directly from that map with zero extra API calls.
* `fabrica pool status` inspects each write App's `installation.permissions` and displays optional capability badges (`checks: write`, `statuses: read`), emitting a non-fatal upgrade hint (`https://github.com/settings/apps/<app-slug>/permissions` + repository installation acceptance prompt) whenever either optional scope is missing.
* Under `mode: auto`, if a runtime `POST` or `PATCH /repos/{owner}/{repo}/check-runs` fails with HTTP `403`, `404`, or `501` (e.g., permission revoked mid-run or unsupported GHES endpoint), the runner emits `check_run.publish_failed`, latches Check Run publishing off for the remainder of the process, and continues the stage normally without blocking PR creation, peer review, or merge. Transient `5xx`/`429` failures retry through `GhClient`'s existing adaptive backoff and then degrade non-fatally under `auto` (or escalate under `enforce`).

### 3. Bounded inline annotations vs. PR review comments

#### Payload budgets and GitHub 50-annotation chunking

GitHub enforces a hard limit of **50 annotations per `POST`/`PATCH` request** and **65,535 characters** for `output.summary` and `output.text`. Every Check Run builder in `crates/fabrica-core` enforces deterministic bounds before calling `fabrica-github`:

* **Text budgets:** `output.title` `<= 128` chars; `output.summary` `<= 32,768` UTF-8 bytes; `output.text` `<= 32,768` UTF-8 bytes; per-annotation `message` `<= 1,024` UTF-8 bytes and `title` `<= 255` chars. Every field MUST pass through `SecretRedactor` ([ADR 0003](./0003-stage-prompts-contracts-observability.md)) prior to serialization. Truncated sections append an explicit `... (truncated; N bytes omitted)` notice.
* **Annotation cap and chunking:** `checks.github_check_runs.max_annotations` defaults to `50` with a hard ceiling of `100` (for a fresh Check Run, at most 2 write calls: initial `POST` carrying up to `min(50, max_annotations)` annotations, followed by at most one `PATCH` carrying annotations `51..=max_annotations`).
* **Append-only `PATCH` retry reconciliation:** GitHub's `PATCH /repos/{owner}/{repo}/check-runs/{check_run_id}` **appends** supplied `output.annotations` to the Check Run rather than replacing previously persisted annotations (and provides no delete/replace endpoint for annotations), whereas `status`, `conclusion`, `output.title`, `output.summary`, and `output.text` are replaced atomically. Simply replaying a `POST` or `PATCH` batch after a crash retry or ambiguous response (timeout, transport reset, or `5xx` where GitHub may have already accepted the write) would duplicate diagnostics and exceed `max_annotations`. Upserts MUST therefore reconcile against server state:
  * Status- or summary-only `PATCH` updates carrying no annotations MUST omit `output.annotations` entirely.
  * When an initial `POST` or a chunked `PATCH` fails with an **ambiguous** response, or when Section 1's upsert finds an existing Check Run for `(app_id, name, head_sha)`, the adapter MUST re-query the Check Run ID (if `POST` was ambiguous) and fetch already-persisted annotations via `GET /repos/{owner}/{repo}/check-runs/{check_run_id}/annotations?per_page=100` (paginating if needed) before sending any `PATCH` with annotations.
  * Compute `existing_count` and the set of already-persisted normalized `(path, start_line, end_line, annotation_level, message)` tuples (`existing_keys`), then compute `remaining_cap = max_annotations.saturating_sub(existing_count)`.
  * Filter the prioritized, deduplicated desired annotation list to drop any tuple already in `existing_keys`, and truncate the remaining missing annotations to at most `remaining_cap` items.
  * If `remaining_cap == 0` or no missing annotations remain, send `PATCH` **without** `output.annotations` to update `status`/`conclusion`/`output.summary`/`output.text` (including the `+N additional diagnostic(s) omitted` notice in `output.summary` whenever desired diagnostics could not be attached). Otherwise, append only the missing annotations in sequential `<= 50`-item `PATCH` batches, advancing confirmed progress in memory and re-reading `GET /check-runs/{check_run_id}/annotations` before retrying any subsequent ambiguous `PATCH` response.
* **Deterministic priority ordering:** Before truncating to `max_annotations`, sort candidate annotations by severity (`failure` > `warning` > `notice`), then lexicographically by `(path, start_line, title)` and deduplicate exact `(path, start_line, end_line, annotation_level, message)` tuples. When diagnostics exceed `max_annotations`, append a notice to `output.summary` (`+N additional diagnostic(s) omitted; inspect output.text or local check logs`).
* **Path and line validation:** Every annotation MUST have a normalized repo-relative POSIX `path` (no leading `/`, no `..`), `1 <= start_line <= end_line`, and `start_column`/`end_column` omitted whenever `start_line != end_line` (matching GitHub's HTTP `422` validation rules). Diagnostics lacking a valid file/line stay in `output.summary`/`output.text` rather than fabricating synthetic `path: "."` or line-1 annotations.

#### Structured diagnostic sources

1. **`fabrica/test-validity` ([ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) amendment):**
   * Maps anti-weakening findings (`test_validity.integrity_violation`: newly added `#[ignore]`/`.skip`/`.only` markers, deleted test functions, advisory `test_config_paths` edits) directly to inline annotations using the diff scanner's exact `(path, line)` coordinates (`failure` in `enforce` mode, `warning` in `advisory` mode, `notice` for advisory `test_config_paths`).
   * Maps vacuous tests (`BaseOutcome::PassedAtBase`) and flaky head tests to inline annotations whenever the structured test report (JUnit XML `file`/`line`) or `#[cfg(test)]` splicer provides exact coordinates; otherwise records them in the `output.summary` Markdown table.
2. **`fabrica/local-check` (deterministic opt-in parsers only):**
   * `checks.local_command` remains an arbitrary repository command; Fabrica does **not** run brittle heuristics across unstructured prose.
   * When `checks.github_check_runs.annotations: true` (default) and a local check fails (or emits warnings), a pure parser in `fabrica-core` extracts annotations exclusively from two well-defined formats:
     * **GitHub Actions workflow commands** (`::error file=...,line=...,endLine=...,title=...::message`, `::warning ...`, `::notice ...`)—allowing any adopting repository's `./tools/check` to emit standard annotations natively.
     * **PR-diff-scoped `path:line[:col]: error|warning: message` lines** (covering `rustc`/Clippy, `tsc`, Oxlint, `markdownlint`, and `pytest` short tracebacks), accepted **only** when `path` resolves to a file present in the PR's changed files (`changed_files`) so out-of-diff noise is never attached.
3. **Stage 4 peer review findings remain PR Review comments:**
   * Line-level findings from Stage 4 (`review`) MUST continue to be submitted via `POST /repos/{owner}/{repo}/pulls/{pr}/reviews` ([ADR 0003](./0003-stage-prompts-contracts-observability.md)), never migrated into `fabrica/peer-review` annotations. PR Review comments support threaded replies, Stage 5a `resolveReviewThread`, outdated-hunk tracking, and native `APPROVE`/`REQUEST_CHANGES` review state—none of which Check Run annotations support. `fabrica/peer-review` summarizes verdict, reviewer model, finding counts, and a link to the PR review in `output.summary`.

### 4. Complementing (not replacing) [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) HTML comment markers

Issue `#221` (cross-referenced in `#224`) is settled in [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md). Two hard GitHub platform constraints govern how Check Runs interact with ADR 0016's marker catalog:

1. **Commit-scoped vs. PR/Issue-scoped durability:** Check Runs attach strictly to a single `head_sha`. Cross-commit PR state (retry counters spanning Stage 5a/5b/5c pushes, `needs-human` label-reset windows, PR-lifetime trace anchors) and pre-PR Issue state (decomposition proposals, lineage, security findings, backlog table delimiters) cannot live authoritatively on a single commit's Check Run.
2. **`GH_TOKEN` and pre-upgrade App parity:** Personal access tokens cannot call `POST /repos/{owner}/{repo}/check-runs` (GitHub returns HTTP `403`), and pre-upgrade App pools lack `checks: write`. Removing any authoritative marker would break `GH_TOKEN` agents and `mode: auto` fallback.

Therefore, **Check Runs complement—never replace—authoritative [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) markers:**

| Surface / [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) marker                                                               | Scope           | Disposition with ADR 0020 Check Runs                                                                                                                      | Rationale                                                                                                                                     |
|---------------------------------------------------------------------------------------------------------------------------------------------------------------|-----------------|-----------------------------------------------------------------------------------------------------------------------------------------------------------|-----------------------------------------------------------------------------------------------------------------------------------------------|
| PR body `## Validation` (local check block)                                                                                                                   | Per-PR / latest | **Compact PR body + rich Check Run:** keep a concise 1-2 line summary + Check Run link in `## Validation`; full logs/annotations in `fabrica/local-check` | Keeps PR descriptions scannable while preserving full detail in Checks UI and `GH_TOKEN` fallback                                             |
| `fabrica:test-validity` + PR body table ([ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md))                                               | Per-`head_sha`  | **Dual-write:** publish full table + annotations in `fabrica/test-validity`; keep `fabrica:test-validity` marker + summary in `## Validation`             | Preserves `GH_TOKEN` parity, Stage 4 read-only prompt context without extra API calls, and ADR 0016 validation                                |
| `fabrica:review-claim` ([ADR 0006](./0006-github-app-agent-identities.md))                                                                                    | Per-`head_sha`  | **Retain marker for arbitration; mirror live status in `fabrica/peer-review` (`in_progress`)**                                                            | Multi-peer race arbitration requires comment-ID tie-breaking across mixed App/`GH_TOKEN` pools                                                |
| `fabrica:attempt` ([ADR 0003](./0003-stage-prompts-contracts-observability.md))                                                                               | Cross-commit PR | **Retain unchanged (authoritative)**                                                                                                                      | Retry budgets span multiple `head_sha` pushes and reset strictly against PR `needs-human` unlabel events                                      |
| `fabrica:trace` ([ADR 0003](./0003-stage-prompts-contracts-observability.md), [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md)) | Per-PR lifetime | **Retain unchanged (authoritative);** echo `trace_id` prefix in Check Run `external_id` and `output.summary`                                              | PR-lifetime join key consumed by Stage 4, completion metrics, and [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) reconciler |
| `fabrica:idempotency`                                                                                                                                         | Issue/PR/Adv    | **Retain unchanged (authoritative)**                                                                                                                      | Guards Issue, comment, review, and Security Advisory creation without a commit SHA                                                            |
| `fabrica:decomposition`, `fabrica:decomposition-declined`, `fabrica:lineage`                                                                                  | Issue-scoped    | **Retain unchanged (authoritative)**                                                                                                                      | Issue-scoped prior to PR/branch creation                                                                                                      |
| `fabrica:security-finding`                                                                                                                                    | Advisory/Issue  | **Retain unchanged (authoritative)**                                                                                                                      | Attached to private Security Advisories or `security` issues, never commits                                                                   |
| `fabrica:backlog:start` / `end`                                                                                                                               | Backlog Issue   | **Retain unchanged (authoritative)**                                                                                                                      | Structural delimiters in the central Backlog Issue body                                                                                       |

#### Canonical Check Run `external_id` format

Every Fabrica Check Run sets a deterministic, machine-correlatable `external_id` matching `^fabrica:v1:[a-z0-9-]+:[0-9]+:[0-9]+:[0-9a-f]{16}$` (<= 96 ASCII characters):

```text
fabrica:v1:<gate>:<issue_number>:<pr_number>:<trace_id_prefix_16>
```

For example: `fabrica:v1:local-check:224:361:4d8f2a1c9b7e3051` (or `0` for `pr_number` if a pre-PR push occurs in Stage 3 before `POST /pulls` returns, updated via `PATCH` once the PR number is known if desired, or published immediately after `POST /pulls` so `pr_number` is always populated). Publishing author Check Runs right after `POST /pulls` in Stage 3 (and right after `git push` in Stage 5, where `pr_number` is already known) guarantees `pr_number` is always positive and valid.

### 5. Interactive Check Run actions (`requested_action`) — deferred to webhooks (`#227`)

GitHub's Checks API allows attaching up to three action buttons (`actions: [{ label, description, identifier }]`) to a Check Run, but button clicks are delivered **exclusively** as `check_run` webhook events (`action: "requested_action"`). GitHub provides no REST or GraphQL endpoint to poll pending `requested_action` clicks. On `main`, `build_agent_app_manifest` explicitly sets `hook_attributes.active: false` and `default_events: []`, and webhook routing (`#227`) is not yet designed or implemented.

Accordingly, this ADR scopes interactive actions cleanly:

1. **Do not emit `actions: [...]` before `#227`:** Publishing Check Run action buttons without an active webhook receiver renders broken buttons in GitHub's PR UI that silently fail when clicked. Runners MUST omit `actions` until `#227` ships verified webhook delivery.
2. **Existing zero-webhook human flows remain first-class:**
   * **Stage 6 human merge gate:** Authorized humans approve the exact `head_sha` via a native GitHub `APPROVED` PR review ([ADR 0002](./0002-issue-agent-lifecycle.md) amendment 2026-12-12) or click Merge directly.
   * **Stage retry / escalation reset:** Authorized humans remove the `needs-human` label on the PR to reset GitHub-backed retry counters ([ADR 0003](./0003-stage-prompts-contracts-observability.md)).
   * **[ADR 0011](./0011-automated-issue-decomposition.md) decomposition approval — permanently excluded from Check Run actions:** Decomposition operates on Issues before any branch or commit exists, so no `head_sha` or Check Run is present; `/fabrica approve-split` and `/fabrica decline-split` remain the canonical Tier 2 human interface.
3. **Reserved contract for `#227` (GitHub App Webhooks):** When `#227` introduces webhook ingestion, interactive actions on `fabrica/human-merge-gate` (`identifier: "approve_merge"`, `label: "Approve merge"`) and escalated Check Runs (`identifier: "retry_stage"`, `label: "Retry stage"`) MAY be enabled behind an explicit opt-in webhook config flag, subject to three non-negotiable security invariants:
   * Constant-time HMAC-SHA256 (`X-Hub-Signature-256`) verification of the `check_run` webhook payload.
   * Live [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) Tier 2 `is_authorized_human(sender)` verification on the clicking user (rejecting `[bot]` accounts, configured pool agents, and non-`write`/`maintain`/`admin` users fail-closed).
   * Exact `check_run.head_sha == pr.head.sha` freshness verification plus a durable human-attributable PR audit comment (recording `by=@<sender>` and `head=<sha>`) before transitioning `fabrica/human-merge-gate` or removing `needs-human`.

### 6. Unified CI status gating (Check Runs + legacy Commit Statuses)

#### Combined ETag-cached REST instead of GraphQL `statusCheckRollup`

To unify Check Runs and legacy Commit Statuses without regressing polling efficiency, `GhClient::get_check_runs_info` (`crates/fabrica-github/src/gh.rs`) reads **both** REST endpoints using existing conditional `ETag`/`If-None-Match` caching (`get_paginated(..., true, ...)`):

1. `GET /repos/{owner}/{repo}/commits/{encoded_ref}/check-runs?per_page=100` (existing Check Runs query).
2. When `checks.include_commit_statuses: true` (default): `GET /repos/{owner}/{repo}/commits/{encoded_ref}/status?per_page=100` (returns GitHub's `CombinedCommitStatus` envelope `{ state, total_count, statuses: [...] }`, already server-deduplicated to the latest status per `context`, paginated via `Link: rel="next"` if >100 contexts exist).

Why Combined REST over GraphQL `statusCheckRollup`:

* **Preserves `304 Not Modified` rate-limit efficiency:** GitHub's GraphQL endpoint (`POST /graphql`) does not support `ETag`/`If-None-Match`. Stage 5b polls every `polling.ci_poll_interval_seconds` (default `30s`, up to 60 polls per PR) and Stage 1 Tier 2 polls every `60s`. Combined REST returns `304 Not Modified` (zero rate-limit cost) on unchanged polls—including repositories with zero legacy Commit Statuses (`statuses: []`).
* **Uniform commit-SHA and branch-ref support:** Both endpoints accept either a 40-hex `head_sha` or a URL-encoded branch ref (`main` / default branch), giving Stage 5b identical PR-head and default-branch baseline queries without maintaining two divergent GraphQL schemas.
* **Isolated permission degradation:** `GhClient` probes `GET /commits/{ref}/status` even without an advertised `statuses: read` grant because public repositories can allow the read. Only an explicit HTTP `403` access denial for the integration or personal access token switches that repository to Check Runs alone. The client warns once and skips status polling across refs until a successful uncached Stage 6 status read, App token renewal (which refreshes installation grants) or client recreation. Rate limits and other failures remain subject to retry and escalation, never cached as denials.

#### Additive `CheckRunInfo` contract and legacy Commit Status state mapping

Extend `CheckRunInfo` in `crates/fabrica-core/src/convergence.rs` additively (preserving full serde backward compatibility via `#[serde(default)]`):

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiCheckKind {
    #[default]
    CheckRun,
    CommitStatus,
}

pub struct CheckRunInfo {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub kind: CiCheckKind,
    pub workflow_name: Option<String>,
    pub status: String,
    pub conclusion: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub run_id: Option<u64>,
    pub run_attempt: u32,
    pub runner_label: Option<String>,
    #[serde(default)]
    pub details_url: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub app_slug: Option<String>,
}
```

Legacy Commit Status entries from `CombinedCommitStatus.statuses` map deterministically into `CheckRunInfo`:

| Legacy Commit Status `state` | `kind`         | `status`        | `conclusion`        | `summarize_check_runs` effect                                     |
|------------------------------|----------------|-----------------|---------------------|-------------------------------------------------------------------|
| `pending`                    | `CommitStatus` | `"in_progress"` | `None`              | `all_terminal = false` -> `CiCheckStatus::Pending`                |
| `success`                    | `CommitStatus` | `"completed"`   | `Some("success")`   | Terminal passing (`is_check_passing_conclusion == true`)          |
| `failure`                    | `CommitStatus` | `"completed"`   | `Some("failure")`   | Terminal failing (`is_check_failing_conclusion == true`)          |
| `error`                      | `CommitStatus` | `"completed"`   | `Some("error")`     | Terminal failing (`is_check_failing_conclusion == true`)          |
| *(any unrecognized string)*  | `CommitStatus` | `"completed"`   | `Some(<raw_lower>)` | Fail-closed: terminal failing (never silently treated as passing) |

Additional field mappings for `CiCheckKind::CommitStatus`:

* `id`: `status.id` (`u64`)
* `name`: `status.context` (e.g., `"ci/circleci: build"`, `"codecov/project"`)
* `started_at`: `status.created_at`; `completed_at`: `status.updated_at` when terminal (`None` when `pending`)
* `run_id`: `None`; `run_attempt`: `1`; `workflow_name`: `None`; `runner_label`: `None`; `app_slug`: `None`
* `details_url`: `status.target_url`; `description`: `status.description`

#### Deduplication, Stage 5b failure attribution, and telemetry hygiene

1. **Kind-qualified deduplication:** Update `latest_check_runs_by_name` (`crates/fabrica-core/src/convergence.rs`) to key by `(check.kind, check.name.trim().to_ascii_lowercase())` so a Check Run and a legacy Commit Status sharing the same display name (for example, `"ci/build"`) never shadow one another. Stage 5b `classify_ci_failure` and `has_main_baseline_recovered_for_checks` match default-branch baseline records on the same `(kind, lower_name)` pair.
2. **Stage 5b failure attribution for `CommitStatus`:**
   * Default-branch matching context is `success` → `CiFailureClass::PrRegression` → invokes Stage 5b `ci_fix`. Because `run_id` is `None`, `stage5.rs` skips `get_failed_run_logs` and injects a synthetic `FailedJobLog` containing the redacted `context`, `state` (`failure`/`error`), `description`, and `target_url` (within `prompts.budgets.ci_logs_bytes`, wrapped in `<untrusted_ci_logs>`) so `ci_fix` receives actionable signal.
   * Default-branch matching context is `failure` or `error` → `CiFailureClass::InheritedFromMain` → waits for default-branch baseline recovery identically to Check Runs.
   * Default-branch matching context is `pending` (or `missing` while other default-branch checks remain non-terminal) → `has_pending_main_baseline_for_failures` waits for the baseline to settle before classifying.
   * Default-branch matching context is `missing` on a terminal baseline (e.g., PR-only preview check) → `CiFailureClass::Unknown` → escalates to `needs-human`.
   * **Infra-flake / `state == "error"` with `run_id: None`:** When a failing Commit Status matches an infrastructure-flake marker in `description` (and no GitHub Actions `run_id` exists to invoke `gh run rerun --failed`), Stage 5b routes through its existing `missing_run_id_checks` escalation path **without** consuming `limits.max_ci_fix_attempts`, surfacing `target_url` so a human can retrigger the external CI system.
3. **Telemetry deduplication and baseline protection ([ADR 0003](./0003-stage-prompts-contracts-observability.md) amendment):**
   * Key Stage 5's `seen_completed_checks` set by `(CiCheckKind, String, u64, u32)` (`(kind, head_sha, id, run_attempt)`) because GitHub Check Run IDs and Commit Status IDs come from separate numeric sequences.
   * Add optional field `check_kind` (`"check_run"` | `"commit_status"`) to `ci.check.completed`.
   * Because legacy Commit Statuses overwrite `created_at` on each status post (making `updated_at - created_at` typically `0ms`, not true execution duration), `check_run_duration_ms` returns `None` for `CiCheckKind::CommitStatus` and Stage 5 omits `METRIC_CI_CHECK_DURATION_MS` for Commit Statuses so [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) `execution_baselines` are never polluted by synthetic zero durations.

### 7. Configuration, telemetry, and crate placement

#### Additive `.fabrica/config.yml` (`version: 1`) extensions

```yaml
checks:
  local_command: ./tools/check
  local_timeout_seconds: 600
  include_commit_statuses: true # Read legacy /commits/{ref}/status alongside /check-runs (default: true)
  github_check_runs:
    mode: auto                  # off | auto | enforce (default: auto)
    annotations: true           # Attach structured output.annotations when available (default: true)
    max_annotations: 50         # Per-check-run cap (1..=100; chunked <= 50 per request)
```

Config validation rules:

* `checks.github_check_runs.mode` accepts `off`, `auto`, or `enforce` (default `auto`).
* `checks.github_check_runs.max_annotations` MUST lie in `1..=100` (default `50`).
* Existing `.fabrica/config.yml` files specifying only `local_command` and `local_timeout_seconds` remain 100% valid with zero edits.

#### Additive structured NDJSON telemetry (`telemetry_schema_version: 1`)

| Event name                       | Level  | Required event-specific fields                                                                   |
|----------------------------------|--------|--------------------------------------------------------------------------------------------------|
| `check_run.published`            | `info` | `check_name`, `check_run_id`, `head_sha`, `status`, `conclusion`, `annotations_count`, `updated` |
| `check_run.publish_failed`       | `warn` | `check_name`, `head_sha`, `http_status`, `mode`, `degraded_to_fallback`, `details`               |
| `ci.statuses_permission_missing` | `warn` | `repo`, `actor`, `fallback` (emitted at most once per `GhClient`)                                |

#### Rust workspace crate placement ([ADR 0012](./0012-rust-workspace-crate-architecture-and-testing.md))

| Crate            | Kind           | Responsibility for ADR 0020                                                                                                                                                                                                                                                |
|------------------|----------------|----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `fabrica-core`   | Contract       | `ChecksConfig` extensions, `CiCheckKind`, `CheckRunInfo` extensions, `is_fabrica_managed_check`, kind-qualified dedup, Check Run payload/annotation builders & parsers, `external_id` formatter, `GitHubAgentPort` Check Run upsert methods, updated App manifest builders |
| `fabrica-github` | Implementation | `GhClient` combined ETag-cached `/commits/{ref}/check-runs` + `/commits/{ref}/status` reader with `403` fallback, `POST`/`PATCH /repos/{owner}/{repo}/check-runs` with `<= 50`-annotation chunking & existing-annotation reconciliation, `AgentAppCapabilities` extraction |
| `fabrica-agent`  | Implementation | Stage 3/4/5/6 `fabrica/*` Check Run publication, `fabrica/*` self-exclusion in CI watchers, Stage 5b `CommitStatus` log injection & attribution, compact PR `## Validation` rendering, telemetry emission                                                                  |
| `fabrica-runner` | Binary         | `fabrica doctor` & `fabrica pool status` `checks: write` / `statuses: read` capability checks (`WARN` under `auto`, exit `1` under `enforce`), composition wiring, and multi-adapter integration tests                                                                     |

## Alternatives considered

### 1. GraphQL `statusCheckRollup` instead of Combined ETag-cached REST

Querying `PullRequest.commits(last: 1).nodes[0].commit.statusCheckRollup` fetches both `CheckRun` and `StatusContext` nodes in a single request when uncached. We rejected GraphQL as the primary CI polling reader because: (1) GitHub's GraphQL API does not support `ETag`/`If-None-Match` `304 Not Modified` responses, multiplying rate-limit spend across 30-second Stage 5b and 60-second Stage 1 polls; (2) Stage 5b requires querying both PR `head_sha` and `origin/<default>` branch refs, which require distinct GraphQL query shapes; (3) requesting `StatusContext` without `statuses: read` can trigger GraphQL `errors` that disrupt the entire query; and (4) GraphQL `StatusContext` lacks numeric IDs and duration timestamps. GraphQL `statusCheckRollup` may still be evaluated later strictly for batched multi-PR Stage 1 summaries if fleet sizes outgrow ETag-cached REST.

### 2. Replacing `fabrica:attempt` and `fabrica:review-claim` markers with Check Run metadata

Moving retry counters and review-claim arbitration exclusively into Check Run `external_id` or `output.text` would reduce PR conversation comments. We rejected full replacement because Check Runs are strictly commit-scoped (breaking cross-commit retry counters and `needs-human` timeline resets), cannot be written by `GH_TOKEN` machine-user accounts, and cannot provide total comment-ID ordering across mixed App/`GH_TOKEN` peer pools for Stage 4 claim races.

### 3. Making `checks: write` and `statuses: read` mandatory immediately on startup

Adding `checks` and `statuses` to `REQUIRED_AGENT_APP_WRITE_PERMISSIONS` unconditionally would guarantee uniform capabilities. We rejected a hard cutover because every existing agent pool provisioned under [ADR 0006](./0006-github-app-agent-identities.md) would fail `fabrica doctor` with exit code `1` immediately upon upgrading `fabrica`. Defaulting to `checks.github_check_runs.mode: auto` with `WARN` diagnostics and an opt-in `enforce` mode delivers zero-downtime upgrades.

### 4. Migrating Stage 4 peer review inline findings into Check Run `output.annotations`

Posting Stage 4 code review findings as Check Run annotations would consolidate feedback in the Checks tab. We rejected this because Check Run annotations are static and non-threaded—breaking Stage 5a's `resolveReviewThread` loop, reviewer discussion threads, outdated-diff tracking, and native `APPROVE`/`REQUEST_CHANGES` branch-protection semantics.

### 5. Emitting interactive Check Run `actions` buttons ahead of webhook support (`#227`)

Declaring `actions: [{ identifier: "approve_merge", ... }]` immediately would expose buttons in the PR Checks UI right away. We rejected this because GitHub provides no polling API for `requested_action`; with `hook_attributes.active: false`, clicking the button produces a silent failure for human reviewers.

### 6. Having the authoring agent publish an aggregate `fabrica/peer-review` Check Run

Publishing a single `fabrica/peer-review` Check Run from the authoring agent would simplify multi-approval aggregation under `review.required_approvals == 2`. We rejected this because letting the PR author's App write its own peer-review pass breaks separation of duties ([ADR 0002](./0002-issue-agent-lifecycle.md), [ADR 0006](./0006-github-app-agent-identities.md)).

## Consequences

### Positive

* **Eliminates silent CI blindness in adopting repositories:** Downstream teams using Jenkins, CircleCI, Buildkite, Codecov, or Vercel Commit Statuses get immediate, ETag-efficient Stage 1/4/5b/6 gating and default-branch attribution with zero configuration changes.
* **Native Checks UI and Ruleset readiness:** GitHub App pools gain structured `head_sha`-pinned Check Runs (`fabrica/local-check`, `fabrica/test-validity`, `fabrica/peer-review`, `fabrica/human-merge-gate`) with bounded inline annotations, compact PR descriptions, and a clean path to server-enforced Repository Rulesets (`#228`).
* **Zero breaking upgrades and full `GH_TOKEN` parity:** Existing App pools continue running seamlessly under `mode: auto` until operators grant `checks: write` and `statuses: read`, while `GH_TOKEN` machine-user pools retain 100% functional parity via [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) markers and `## Validation`.
* **No self-blocking feedback loops or baseline pollution:** Strict `fabrica/*` self-exclusion and `CommitStatus` duration omission protect Stage 4/5b convergence and [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) `execution_baselines`.

### Trade-offs and operational considerations

* **Manual App permission upgrade for existing pools:** GitHub App manifest changes apply only to newly provisioned Apps (`fabrica pool provision`); operators with existing pools must add `Checks: Read & write` and `Commit statuses: Read-only` in each App's GitHub settings and accept the updated installation permissions on target repositories (guided by `fabrica doctor` and `fabrica pool status`).
* **One extra ETag-cached REST `GET` per CI poll:** Reading `/commits/{ref}/status` alongside `/commits/{ref}/check-runs` adds one initial request per `(repo, ref)` (subsequent unchanged polls return `304 Not Modified` at zero rate-limit cost). Repositories that exclusively use GitHub Actions Check Runs can disable it via `checks.include_commit_statuses: false` if desired.
* **Interactive Check Run buttons await `#227`:** One-click Check Run action buttons (`approve_merge`, `retry_stage`) remain deferred until GitHub App Webhooks are deployed, though native PR `APPROVE` reviews and `needs-human` label removal already cover both workflows without extra infrastructure.

## Follow-up decisions

Recommended implementation sequence for `needs-triage` follow-up stories:

1. **Unified CI status reading (`fabrica-core`, `fabrica-github`, `fabrica-agent`, `fabrica-runner`):**
   * Add `CiCheckKind`, additive `CheckRunInfo` fields, `is_fabrica_managed_check` / `filter_external_ci_checks`, kind-qualified `latest_check_runs_by_name` and `classify_ci_failure`, and `checks.include_commit_statuses` config.
   * Extend `GhClient::get_check_runs_info` with ETag-cached `GET /commits/{ref}/status?per_page=100` and isolated `403` fallback (`ci.statuses_permission_missing`), update Stage 5b `CommitStatus` log injection and `seen_completed_checks` dedup key, omit synthetic `0ms` commit-status durations, and add `statuses: read` to `fabrica pool` manifests and `fabrica doctor` / `fabrica pool status`.
2. **Native `fabrica/*` Check Run publishing and bounded annotations (`fabrica-core`, `fabrica-github`, `fabrica-agent`, `fabrica-runner`):**
   * Add `checks.github_check_runs` (`mode`, `annotations`, `max_annotations`), `external_id` formatter, deterministic workflow-command / diff-scoped annotation parser, `<= 50`-annotation chunking with append-only `PATCH` reconciliation via `GET /check-runs/{check_run_id}/annotations`, `POST`/`PATCH /repos/{owner}/{repo}/check-runs` adapter methods, and `AgentAppCapabilities`.
   * Wire `fabrica/local-check`, `fabrica/peer-review`, and `fabrica/human-merge-gate` publication across Stages 3–6 (reusing `evaluate_human_merge_gate`, reconciling live PR/issue labels at Stage 6, and transitioning to `success` on verified exact-head approval before manual-merge handoff), compact PR `## Validation` rendering when Check Runs succeed, `checks: write` in `build_agent_app_manifest`, and `fabrica doctor` / `fabrica pool status` `auto` vs. `enforce` checks.
3. **`fabrica/test-validity` Check Run integration:**
   * Publish `fabrica/test-validity` with anti-weakening and vacuous-test inline annotations alongside the `fabrica:test-validity` PR-body marker when [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) `checks.test_validity` is implemented.
4. **Deferred — Interactive Check Run `requested_action` buttons (`#227`) and Repository Rulesets (`#228`):**
   * Revisit `approve_merge` and `retry_stage` Check Run `actions` in `#227` (GitHub App Webhooks) under Section 5's HMAC + [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) Tier 2 security invariants, and document `fabrica/human-merge-gate` / `fabrica/local-check` required-check recipes in `#228` (Repository Rulesets).
