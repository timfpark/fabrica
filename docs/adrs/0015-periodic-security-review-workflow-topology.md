---
title: "ADR 0015: Periodic Security Review Workflow Topology"
description: Defines Fabrica's first non-feature-delivery workflow topology (security_review) covering triggers and pool coordination, dual-mode watermark persistence, read-only scan and cross-model peer verification, safe-by-default disclosure and deduplication, and telemetry
author: Tim Park
ms.date: 2026-12-13
ms.topic: concept
subsystems:
  - agent
  - config
  - observability
  - backlog
keywords:
  - adr
  - security review
  - workflow topology
  - cross-model verification
  - security advisory
  - watermarks
  - deduplication
  - observability
estimated_reading_time: 16
---

## Decision summary

* Status: Accepted (2026-12-12); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (adds optional Tier 4 opportunistic workflow scheduling, `fabrica run --workflow security_review`, and `.fabrica/config.yml` `security_review` extensions), [ADR 0003](./0003-stage-prompts-contracts-observability.md) (adds `security_scan` and `security_verify` stage templates, JSON output contracts, `fabrica:security-finding` markers, and `security_review.*` NDJSON events), [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) (generalizes named Git-ref locks for `refs/fabrica/locks/security_review` with per-lock TTL clamping, non-force CAS lease renewal, and the `security_review` lock purpose), [ADR 0006](./0006-github-app-agent-identities.md) (adds optional `repository_advisories: write` GitHub App permission for private advisory draft filing), and [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) (adds optional Phase 2 `workflow_watermarks` ledger storage); amended 2026-12-17 by [ADR 0028](./0028-composable-workflow-topologies.md) (defer shared workflow registry).
* Subsystems: `agent`, `config`, `observability`, `backlog`
* **Concrete N=2 workflow design (`security_review`):** Specifies periodic security review alongside `feature_delivery`, reusing read-only Copilot CLI sandboxing (`fabrica-copilot`), disposable worktrees (`fabrica-git`), GitHub App identities (`fabrica-github`), and open-ended `WorkflowId` / `StageId` telemetry (`#127`). The opt-in settings and commands below are an implementation contract, not shipped execution as of [ADR 0028](./0028-composable-workflow-topologies.md).
* **Four triggers with universal cooldowns and single-flight pool coordination:** Supports periodic interval schedules, commit-delta thresholds since `last_audited_sha`, SemVer release-tag hooks (all gated by `min_interval_hours` cooldown against `last_attempt_at`), and on-demand CLI runs (`fabrica run --workflow security_review`). Pool agents evaluate triggers opportunistically at idle Tier 4 (strictly below feature-delivery Tiers 1–3) and coordinate through an atomic, CAS-renewable Git-ref lock (`refs/fabrica/locks/security_review`) amending [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) with per-lock TTL clamping and the `security_review` lock purpose.
* **Dual-mode watermark persistence (`WorkflowWatermarkStore`) with oldest-first diff chunking:** In stateless GitHub-native mode (`ledger.mode: github`), neutral audit cursors (`last_audited_sha`, `last_completed_at`, `last_attempt_at`, `last_audited_tag`, `subsystem_cursor`—never finding counts or vulnerability payloads) live on an orphan-rooted Git ref (`refs/fabrica/watermarks/security_review`), recording `last_attempt_at` under lock before scanning and advancing `last_audited_sha` only through fully audited oldest-first diff chunks when all required findings are filed or deduplicated. In optional Phase 2 ledger mode (`ledger.mode: api`), the same trait is backed by `workflow_watermarks` in the Telemetry API ([ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)).
* **Read-only `security_scan` + in-run cross-model `security_verify`:** Both stages run strictly read-only against a clean `target_sha` worktree with `copilot.sandbox: true`, `--no-custom-instructions`, read-only `gh` credentials, and `<untrusted_*>` XML framing ([ADR 0003](./0003-stage-prompts-contracts-observability.md)). The outer runner preflights disclosure permissions before scanning, deterministically validates candidate file/line locations, and invokes an adversarial cross-model `security_verify` stage (`models.security_verify`, inheriting `models.review`) inside the same run—preventing public leaks of unverified vulnerability drafts while filtering false positives.
* **Fail-closed disclosure, side-channel hygiene, resilient fingerprinting, and rate limits:** On public repositories under `disclosure_mode: auto`, confirmed `critical`/`high` findings (and all findings by default) are filed exclusively as **private GitHub Repository Security Advisory drafts** and **never** fall back to public issues; on private repositories, `advisory_only` and `private_repo_use_issues: false` are rejected at validation so private repos route cleanly to `needs-triage` + `security` issues. To prevent public-repo metadata side channels, finding-level fields (`fingerprint`, `category`, `severity`, private `target_ref`) are omitted from public stdout/stderr logs (shipped only to private authenticated telemetry sinks), `findings_filed_count` is excluded from the public Git watermark ref, and public repos suppress accepted findings via private advisory dismissal rather than `.fabrica/security-ignore.yml`. Findings are bounded by `max_findings_per_run` and `max_open_findings` (blocking watermark advancement when confirmed findings are rate-limited).
* **First-class non-issue observability (`#127`):** Emits `workflow: "security_review"` and `stage: "security_scan" | "security_verify"` across live fleet heartbeats, OTel correlation, and canonical `security_review.*` NDJSON events—including `verification_precision` to measure cross-model false-positive filtering over time.

## Context

Fabrica's runner currently implements a single fixed 7-stage feature-delivery lifecycle ([ADR 0002](./0002-issue-agent-lifecycle.md)). Roughly 80% of the underlying infrastructure—sandboxed fresh-session Copilot CLI execution (`fabrica-copilot`), cattle worktree management (`fabrica-git`), per-agent GitHub App auth (`fabrica-github`), byte-budgeted prompt rendering with `<untrusted_*>` isolation (`fabrica-core`), and structured telemetry (`fabrica-observability`, `fabrica-telemetry`)—is already workflow-agnostic, and `#127` generalized telemetry contracts to accept open-ended `WorkflowId` and `StageId` identifiers.

Designing a general workflow engine from a single example (`N=1`) risks over-abstracting the wrong boundaries. A periodic security review workflow is the ideal concrete **N=2** topology to build next:

1. **High autonomous value:** Continuously audits recent commits and dormant subsystems for concrete vulnerabilities, uses cross-model adversarial verification to suppress LLM false positives, and feeds verified, deduplicated findings into private security advisories or `needs-triage` issues that enter the normal human triage and feature-delivery pipeline.
2. **Concrete non-PR primitives:** Exercises four capabilities absent from PR-driven feature delivery—(a) time/commit/tag triggers with single-flight pool locking, (b) durable audit watermarks, (c) multi-stage cross-model verification without a PR handoff, and (d) confidentiality-preserving disclosure and finding deduplication—providing real implementation evidence for `#129` (Composable Workflow Topologies).

## Decisions

### 1. Trigger, scheduling, and pool coordination model

#### Workflow identity and opt-in posture

* Canonical `WorkflowId`: `security_review` (matching `feature_delivery`'s `snake_case` convention, conforming to `#127`'s `^[a-z][a-z0-9_-]*$` validation, and aligning with `security_review` config keys, lock purpose, and `security_review.*` NDJSON events).
* Opt-in default: `security_review.enabled: false` in `.fabrica/config.yml`. Existing repositories remain unaffected until enabled.

#### Four trigger mechanisms

All automated triggers evaluate through a single deterministic runner predicate (`should_run_security_review`) against the current `origin/main` tip, GitHub server clock, and persisted watermark. **Every automated trigger enforces `security_review.schedule.min_interval_hours` (default `24`) cooldown against `last_attempt_at`** so persistent errors (such as missing permissions, schema failures, timeouts, or credit exhaustion) can never cause idle pool agents to tight-loop expensive sweeps:

| Trigger        | Config knob                                                    | Eligibility rule                                                                                                                                                                                                                           |
|----------------|----------------------------------------------------------------|--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Interval timer | `security_review.schedule.interval_hours` (default `168`)      | Eligible when `server_now - last_completed_at >= interval_hours` (or no prior watermark exists) **and** `min_interval_hours` cooldown since `last_attempt_at` elapsed.                                                                     |
| Commit delta   | `security_review.schedule.min_commits_since_last_audit` (`25`) | Eligible when `rev-list --count <last_audited_sha>..origin/main >= min_commits` **and** `min_interval_hours` cooldown (default `24`) since `max(last_completed_at, last_attempt_at)` elapsed.                                              |
| Release tag    | `security_review.schedule.on_release_tag` (default `false`)    | Eligible when a SemVer tag on `origin/main` matching `release_tag_pattern` (default `^v[0-9]+\.[0-9]+\.[0-9]+$`) differs from `last_audited_tag` **and** `min_interval_hours` cooldown since `last_attempt_at` elapsed.                    |
| On-demand CLI  | `fabrica run --workflow security_review [--once]`              | Bypasses schedule/delta/cooldown gates for operator runs, CI cron jobs, or targeted sweeps (`--scope diff\|subsystem\|full`, `--since <sha>`).                                                                                             |

#### Pool coordination and single-flight locking

**Amendment to [ADR 0002](./0002-issue-agent-lifecycle.md):** Extend Stage 1 work selection and `fabrica run` dispatch with two execution modes:

1. **Opportunistic Tier 4 in multi-agent pools (default when `security_review.enabled: true`):** When a `fabrica run` agent finds no actionable work in Feature Delivery Tiers 1–3 (owned work, peer PR reviews, eligible Backlog issues), it evaluates `should_run_security_review`. Keeping periodic security reviews at Tier 4 guarantees they never starve PR reviews or active backlog delivery.
2. **Dedicated workflow invocation:** `fabrica run --workflow security_review --once` runs only the `security_review` topology and exits, supporting GitHub Actions scheduled workflows, Kubernetes CronJobs, and local operator audits. (On public repositories, GitHub Actions logs are publicly readable; see Section 4 and Section 5 for mandatory public-repo log redaction.)

**Amendment to [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md):** Generalize Fabrica's atomic Git-ref lease lock to support long-running named workflow locks (`refs/fabrica/locks/security_review`) with three explicit extensions:

* **New `purpose` value:** Add `security_review` to ADR 0004's lock `purpose` enum alongside `claim`, `outcome`, `release`, `complete`, `decompose`, and `groom`.
* **Per-lock TTL clamping:** Each named lock ref clamps its parsed `ttl_seconds` against its own configured TTL (`[10, max(configured_lock_ttl_seconds * 2, 300)]`, falling back to `configured_lock_ttl_seconds` if malformed) rather than clamping all locks to `locks.backlog_ttl_seconds`. For `refs/fabrica/locks/security_review`, `security_review.lock_ttl_seconds` defaults to `900` (15 minutes), giving a clamp range of `[10, 1800]` seconds so peers never prematurely treat a live 900-second sweep lock as stale after 300 seconds.
* **Non-force CAS lease renewal:** Because a scan + verify sweep can run for 10–30 minutes, the outer runner renews `refs/fabrica/locks/security_review` every `ttl_seconds / 3` while active:
  1. Create a new lock commit reusing the default branch tree with `parents: [current_lock_sha]`, preserving `schema_version`, `lock_ref`, `lock_id`, `holder`, `run_id`, `purpose`, `acquired_at`, and `ttl_seconds` while updating `expires_at` (and `renewed_at`) so GitHub stamps a fresh server `committer.date`.
  2. Advance the ref via non-force compare-and-swap (`PATCH /repos/{owner}/{repo}/git/refs/fabrica/locks/security_review`, `force: false`), which GitHub atomically rejects (`422`) if another holder replaced the ref.
  3. On success, update `current_lock_sha` and `my_committer_date` (used by all subsequent pre-write fencing and SHA-checked release calls).
  4. On `404`/`422` or if renewal fails and remaining server-clock TTL drops below `locks.min_remaining_ttl_seconds`, emit `lock.ownership_lost` (`phase: "renew"`), abort the in-progress sweep without filing or updating watermarks, and emit `security_review.failed` (`reason_code: "lock_lost"`). If an agent crashes, the lease expires deterministically via server clock so a peer can safely recover on the next poll.
* **Re-check, disclosure preflight, and attempt stamping under lock:** After acquiring `refs/fabrica/locks/security_review` and **before** spending AI credits on `security_scan`, the runner executes three deterministic steps in order:
  1. Re-read the watermark, re-evaluate `should_run_security_review`, and check the current open Fabrica-filed finding count against `max_open_findings`, aborting cleanly (`security_review.skipped`, `reason_code: "already_satisfied"` or `"open_findings_saturated"`) if satisfied or saturated.
  2. **Preflight disclosure permissions:** Verify that the repository visibility and `disclosure_mode` configuration are valid (rejecting `issue_only` on public repos and rejecting `advisory_only` / `private_repo_use_issues: false` on private repos) and, whenever private Repository Security Advisory drafts are required, verify `repository_advisories: write` permission and that GitHub Repository Security Advisories are enabled on the repository. If preflight fails, persist `last_attempt_at = server_now` to the watermark store, emit `security_review.failed` (`stage: "preflight"`, `reason_code: "filing_blocked"`), and exit without invoking `security_scan`.
  3. **Record attempt timestamp at start:** Persist `last_attempt_at = server_now` to the watermark store (preserving `last_audited_sha`, `last_completed_at`, `last_audited_tag`, and `subsystem_cursor`) immediately before launching `security_scan`. Recording `last_attempt_at` up front ensures every failure mode—stage timeout, schema validation error, credit exhaustion, `filing_blocked`, lock loss, or process crash—automatically engages the `min_interval_hours` cooldown on all automated triggers.

### 2. State and watermark persistence

#### `WorkflowWatermarkStore` port trait

`crates/fabrica-core` defines a narrow `WorkflowWatermarkStore` port trait (`read(repo, workflow) -> Option<Watermark>`, `write(repo, workflow, expected_version, watermark) -> Result<Version>`) supporting both deployment topologies without leaking storage details into runner orchestration.

Watermark payload schema (`schema_version: 1`)—deliberately limited to neutral cursor metadata (omitting finding counts or vulnerability payloads so public Git refs never leak whether a sweep discovered vulnerabilities):

```json
{
  "schema_version": 1,
  "workflow": "security_review",
  "last_audited_sha": "0123456789abcdef0123456789abcdef01234567",
  "last_completed_at": "2026-12-12T18:00:00Z",
  "last_attempt_at": "2026-12-12T18:00:00Z",
  "last_audited_tag": "v0.4.0",
  "subsystem_cursor": 2,
  "last_run_id": "8c2d5e10-4b3a-4f88-9a2e-6d1f0c3b9e21",
  "last_agent": "timfpark-agent-alejandro[bot]"
}
```

#### Stateless GitHub-native backend (`ledger.mode: github`, default)

* Stored as a structured commit message on a dedicated Git ref: `refs/fabrica/watermarks/security_review`, reusing the repository's root tree (zero extra files or commits on `main`, zero noise on GitHub Issues).
* The initial watermark commit is an orphan commit; each subsequent update links the previous watermark commit as its parent and updates the ref via non-force compare-and-swap (`PATCH /repos/{owner}/{repo}/git/refs/fabrica/watermarks/security_review`, `force: false`), providing an immutable, inspectable audit log (`git log refs/fabrica/watermarks/security_review`).
* Updates occur **only** while holding `refs/fabrica/locks/security_review` with pre-write ownership and remaining-TTL fencing ([ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md)).

#### Optional Telemetry API / Ledger backend (`ledger.mode: api`)

**Amendment to [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md):** When Phase 2 central ledger mode is enabled, the Telemetry API stores workflow cursors in a `workflow_watermarks` table (`repo`, `workflow`, `cursor_json`, `version`, `updated_at`) exposed via optimistic-concurrency endpoints (`GET /v1/ledger/watermarks/{workflow}` and `PUT /v1/ledger/watermarks/{workflow}` with `expected_version`), avoiding Git-ref write traffic in large multi-repo pools.

#### Advancement and edge-case invariants

* **Advance only through fully audited commits on clean completion:** `last_audited_sha` advances **only to `chunk_target_sha`** (the highest commit actually included in the audited diff chunk, which equals `origin/main` when the pending diff fits in one budget window), and `last_completed_at`, `last_audited_tag` (when `chunk_target_sha` reaches or passes the tag commit), and `subsystem_cursor` advance **only** after `security_scan`, `security_verify`, and all required filing actions succeed (including clean zero-finding runs). Any stage timeout, schema failure, credit exhaustion, fail-closed advisory API failure, lock loss, or rate-limited finding (`max_findings_per_run` or `max_open_findings` for confirmed findings—and for `needs_human_investigation` findings when `file_uncertain_as_advisory: true`) leaves `last_audited_sha`, `last_completed_at`, `last_audited_tag`, and `subsystem_cursor` unadvanced so no commit range is silently skipped. Unfiled vulnerability payloads and finding counts are **never** written to the Git watermark ref; `last_attempt_at` (already persisted at attempt start) enforces `min_interval_hours` cooldown without tight-looping, while already-filed findings deduplicate by fingerprint on the next run. Under the default `file_uncertain_as_advisory: false`, dropping `needs_human_investigation` verdicts from filing is **intentional** (recorded only as aggregate `uncertain_count` telemetry) so uncertain LLM hunches neither flood human triage nor permanently wedge `last_audited_sha` when no GitHub artifact exists to triage.
* **Targeted on-demand runs do not advance the scheduled watermark:** Invocations with `--since <sha>` or an explicit `--scope` override that differs from the repository's configured `security_review.scope_mode` (including `--scope full`) do **not** advance `last_audited_sha`, `last_completed_at`, `last_audited_tag`, or `subsystem_cursor` so ad-hoc operator audits never skip unaudited commits in the scheduled cursor. Standard `fabrica run --workflow security_review --once` (without `--since` or `--scope` override) advances the watermark normally.
* **First run (no watermark):** Runs a bounded subsystem sweep of `origin/main` (starting at `subsystem_cursor: 0`, never attempting to diff full repository history) and initializes `last_audited_sha = target_sha`.
* **Non-ancestor `last_audited_sha` (history rewrite):** If `last_audited_sha` is not an ancestor of `origin/main`, the runner emits `security_review.watermark_reset` (`warn`) and falls back to a bounded subsystem sweep at `target_sha`.

### 3. Multi-stage scan and cross-model peer-verification contract

#### Read-only execution and prompt isolation

**Amendment to [ADR 0003](./0003-stage-prompts-contracts-observability.md):** Both `security_scan` and `security_verify` execute strictly **read-only** inside a fresh cattle worktree checked out at `target_sha` (`origin/main` HEAD):

* Non-interactive `copilot` CLI with `copilot.sandbox: true`, `--no-custom-instructions`, file-based prompt delivery, and separate read-only `gh` credentials (agent write `GH_TOKEN` remains unreachable from the `copilot` process tree).
* Repository prompt overrides load exclusively from `origin/main` under `.fabrica/prompts/` (`security_scan.md`, `security_scan.append.md`, `security_verify.md`, `security_verify.append.md`), preserving the immutable runner safety and output envelope.
* All code diffs, file contents, `SECURITY.md` excerpts, and candidate findings injected into prompts are enclosed in `<untrusted_*>` XML tags so attacker-controlled code comments or commit messages cannot suppress vulnerabilities or hijack filing behavior.

#### Audit scoping, oldest-first diff chunking, and CLI overrides

Each run selects its audit scope according to `security_review.scope_mode` (`hybrid` | `diff` | `subsystem`, default `hybrid`), or an on-demand CLI override (`--scope diff|subsystem|full`, `--since <sha>`):

* **`diff` (with oldest-first chunking):** Evaluates the first-parent commit chain `<base_sha>..origin/main` ordered **oldest-first** (`c_1, c_2, ..., c_k`, where `base_sha` is `last_audited_sha` or `--since <sha>`). The runner accumulates consecutive commits from `c_1` forward while the filtered unified diff of `<base_sha>..c_i` fits within `prompts.budgets.security_diff_bytes` (default `65536`), setting `chunk_target_sha = c_m` as the run's `target_sha`. On clean completion, `last_audited_sha` advances **only to `chunk_target_sha`**, leaving `chunk_target_sha..origin/main` pending for subsequent runs so no commit range is silently skipped. **Single oversized commit edge case:** If `c_1` alone exceeds `security_diff_bytes`, the runner audits `c_1` alone with deterministic truncation prioritizing security-sensitive source files, sets `diff_truncated: true` in `security_review.started` and `security_review.completed` so truncation is explicit rather than silent, and advances `last_audited_sha` to `c_1` on clean completion so a single large commit never wedges the watermark indefinitely.
* **`subsystem`:** Audits the next subsystem selected by `subsystem_cursor % subsystems.len()` from `security_review.subsystems` (or deterministic sorted top-level workspace crates/directories when omitted), ensuring dormant code paths receive periodic scrutiny.
* **`hybrid` (default):** Audits `<last_audited_sha>..chunk_target_sha` when new commits exist; when caught up (`chunk_target_sha == origin/main`), also rotates through one subsystem per run within `prompts.budgets.total_prompt_bytes` and `security_review.max_credits_per_run`. When the pending diff overflows into multiple chunks (`chunk_target_sha != origin/main`), the run focuses on the oldest-first diff chunk and leaves `subsystem_cursor` unchanged until diff catch-up reaches `origin/main`.
* **On-demand `--scope full` and `--since <sha>`:** `--scope full` sweeps all configured/discovered subsystems at `origin/main` (iterating one subsystem per bounded scan/verify pass within prompt and credit budgets without attempting to diff full Git history). `--since <sha>` overrides `base_sha` for diff auditing (failing fast if `<sha>` is not an ancestor of `origin/main`). As specified in Section 2, targeted runs passing `--since <sha>` or a `--scope` override differing from `security_review.scope_mode` never advance the scheduled watermark.

#### Stage 1: `security_scan` output contract (`schema_version: 1`)

Wrapped in `<!-- fabrica:output:start --> ... <!-- fabrica:output:end -->`:

```json
{
  "schema_version": 1,
  "stage": "security_scan",
  "summary": "Audited 18 commits and crates/fabrica-github; identified 2 candidate findings.",
  "scope_audited": {
    "mode": "hybrid",
    "base_sha": "0123456789abcdef0123456789abcdef01234567",
    "target_sha": "fedcba9876543210fedcba9876543210fedcba98",
    "subsystems": ["crates/fabrica-github"]
  },
  "findings": [
    {
      "finding_id": "f1",
      "title": "Command argument injection via unvalidated branch name in git checkout",
      "severity": "high",
      "cwe": "CWE-88",
      "category": "injection",
      "primary_location": {
        "path": "crates/fabrica-git/src/worktree.rs",
        "start_line": 142,
        "end_line": 156,
        "symbol": "create_worktree"
      },
      "additional_locations": [],
      "evidence": "Branch name from PR headRefName is passed to `git checkout` without `--` separator.",
      "exploitability_rationale": "A fork PR with branch name starting with `-` is interpreted as a git flag when checked out by Stage 4 review.",
      "remediation": "Insert `--` before branch arguments and validate ref names against `git check-ref-format`.",
      "confidence": "high"
    }
  ]
}
```

Deterministic runner pre-verification checks (executed before invoking `security_verify`):

1. Enforce `finding_id` uniqueness (`^f[1-9][0-9]*$`), non-empty `evidence`, `exploitability_rationale`, and `remediation`, and cap `findings.len() <= security_review.max_candidate_findings` (default `15`).
2. Verify every `primary_location.path` exists at `target_sha` and `1 <= start_line <= end_line <= line_count`, discarding hallucinated locations immediately (`filtered_invalid_location_count`) without spending verifier credits.
3. Drop findings below `security_review.min_severity` (default `medium`). If zero candidates remain, skip `security_verify` and complete cleanly.

#### Stage 2: In-run cross-model `security_verify` contract (`schema_version: 1`)

To suppress LLM false positives **without** posting unverified vulnerability drafts to GitHub, the same outer runner invokes a fresh `security_verify` Copilot CLI session using a **different model family** from `security_scan`:

* **Model resolution:** `models.security_verify` if set, otherwise `models.review` (distinct from `models.security_scan`, which inherits `models.default`). At startup, when `security_review.enabled: true`, the runner checks model-family diversity between effective `security_scan` and `security_verify` models and logs a warning if they share the same family (mirroring [ADR 0002](./0002-issue-agent-lifecycle.md) and [ADR 0011](./0011-automated-issue-decomposition.md)).
* **Adversarial verification mandate:** The verifier receives the clean `target_sha` worktree and the surviving `security_scan` findings wrapped in `<untrusted_scan_findings>`. It must independently read the referenced source files and callers, attempt to disprove reachability or exploitability, check existing sanitizers and trust boundaries, and return:

```json
{
  "schema_version": 1,
  "stage": "security_verify",
  "summary": "Confirmed 1 of 2 findings; rejected 1 due to existing allowlist validation.",
  "verdicts": [
    {
      "finding_id": "f1",
      "verdict": "confirmed | false_positive | downgraded | needs_human_investigation",
      "verified_severity": "critical | high | medium | low",
      "verification_rationale": "Traced caller in stage4_review.rs:88; headRefName is passed directly without `--` or ref validation.",
      "exploit_preconditions": "Attacker opens a PR from a fork with a flag-prefixed branch name.",
      "recommended_disclosure": "advisory_draft | issue"
    }
  ]
}
```

Runner-side verdict enforcement:

* Every candidate `finding_id` passed to `security_verify` must have exactly one verdict (missing IDs trigger [ADR 0003](./0003-stage-prompts-contracts-observability.md)'s single non-mutating repair pass).
* Only `verdict == "confirmed"` with `verified_severity >= security_review.min_severity` proceeds to deduplication and filing (plus `needs_human_investigation` when `security_review.file_uncertain_as_advisory: true`).
* `false_positive` and sub-threshold `downgraded` findings are suppressed and recorded in telemetry.
* `needs_human_investigation` findings are **never** filed as public issues. Under the default `security_review.file_uncertain_as_advisory: false`, they are intentionally recorded in telemetry only (`uncertain_count`) and do **not** block watermark advancement (avoiding a permanently wedged `last_audited_sha` when no GitHub artifact exists for human triage). When `security_review.file_uncertain_as_advisory: true`, they are drafted as private advisories under the same fail-closed and rate-limit watermark-blocking rules as confirmed findings.

### 4. Disclosure posture, side-channel hygiene, deduplication, and rate limiting

#### Safe-by-default disclosure routing

Publishing an exploitable vulnerability directly to a public GitHub Issue creates an immediate zero-day exposure. Conversely, GitHub documents Repository Security Advisories for public repositories, so requiring advisory drafts on private repositories would fail closed indefinitely. The runner inspects repository visibility (`GET /repos/{owner}/{repo}` -> `private`) and applies `security_review.disclosure_mode` (`auto` | `advisory_only` | `issue_only`, default `auto`):

| Repository visibility | `disclosure_mode`     | `critical` / `high` (or `advisory_draft`)                                    | `medium` / `low` (`recommended_disclosure: issue`)                                                    |
|-----------------------|-----------------------|------------------------------------------------------------------------------|-------------------------------------------------------------------------------------------------------|
| Public                | `auto`                | **Private Security Advisory draft only**                                     | Private Advisory draft by default; `needs-triage` issue only if `allow_public_hardening_issues: true` |
| Public                | `advisory_only`       | **Private Security Advisory draft only**                                     | **Private Security Advisory draft only**                                                              |
| Public                | `issue_only`          | Rejected at config validation (`error`)                                      | Rejected at config validation (`error`) — `issue_only` is disallowed on public repos                  |
| Private               | `auto` / `issue_only` | `needs-triage` + `security` issue (requires `private_repo_use_issues: true`) | `needs-triage` + `security` issue                                                                     |
| Private               | `advisory_only`       | Rejected at config validation / preflight (`error`)                          | Rejected at config validation / preflight (`error`) — advisories are not supported on private repos   |

* **Private-repository validation rule:** On private repositories, both `disclosure_mode: advisory_only` and `private_repo_use_issues: false` are rejected at config validation / preflight (`error`) rather than failing closed indefinitely.
* **Fail-closed advisory invariant (public repositories):** When routing requires a private GitHub Repository Security Advisory draft (`POST /repos/{owner}/{repo}/security-advisories`), any failure (advisories disabled on the repository, missing `repository_advisories: write` permission, or API error) **MUST NOT** fall back to filing a public GitHub Issue. The runner emits `security_review.filing_blocked` (`reason_code: "advisory_api_unavailable"`), leaves the watermark unadvanced, and stops filing for that finding.
* **GitHub App permissions (amendment to [ADR 0006](./0006-github-app-agent-identities.md)):** Add `repository_advisories: write` as an optional GitHub App permission required only when `security_review.enabled: true` and private advisory drafts are used. `fabrica doctor` and the under-lock preflight check verify this permission when `security_review.enabled: true` without affecting existing feature-delivery pools.
* **Issue filing hygiene:** Filed issues receive `needs-triage` and `security` labels, are never inserted directly into the central Backlog Issue table ([ADR 0002](./0002-issue-agent-lifecycle.md)), assign `security_review.triage_owner` (falling back to repository owner / human fallback), and pass through [ADR 0003](./0003-stage-prompts-contracts-observability.md)'s four-layer credential redaction.

#### Deterministic fingerprinting, public-repo side-channel hygiene, and deduplication

To survive unrelated line-number shifts across commits and avoid LLM formatting drift across models or runs, the **outer runner** (never LLM free text) derives each finding's fingerprint deterministically from runner-validated fields at `target_sha`:

* `category`: lowercase closed-enum category from `security_scan`.
* `canonical_path`: normalized repo-relative POSIX `primary_location.path` verified to exist at `target_sha`.
* `canonical_symbol`: derived deterministically by the runner from `primary_location.symbol` (trimmed, stripped of any leading file/module path prefix, and verified to appear within the validated `[start_line..=end_line]` span at `target_sha`; if absent or unmatched in the span, falls back to the whitespace-normalized enclosing declaration line at `target_sha`).

```text
fp = sha256("v1:" + category + ":" + canonical_path + ":" + canonical_symbol)[0..16]
```

**Public-repository side-channel hygiene:** Because `(category, canonical_path, canonical_symbol)` is drawn from a small, enumerable input space (closed-enum categories, repository paths, and symbols/lines from those files), `fp` is **reversible via offline brute force**. Treating `fp` (or finding counts/severities) as safe for public channels would leak unfixed vulnerability locations even when the advisory draft itself is private. Therefore, on **public repositories**:

1. **No finding-level metadata in public logs:** Runner `stderr`/`stdout` NDJSON logs (including GitHub Actions scheduled workflow logs) MUST omit or redact finding-level identifying fields (`fingerprint`, `category`, `severity`, and private advisory `target_ref`) on `finding_filed`, `finding_deduplicated`, `finding_rate_limited`, and `filing_blocked` events whenever the target repository is public (controlled by `security_review.redact_public_logs`, defaulting to `true` on public repos). Full finding-level fields may be emitted only to authenticated private telemetry sinks (`observability.telemetry_api_url` with `FABRICA_TELEMETRY_INGEST_TOKEN`).
2. **No finding counts in the public Git watermark ref:** `refs/fabrica/watermarks/security_review` records only neutral cursor state (`last_audited_sha`, `last_completed_at`, `last_attempt_at`, `last_audited_tag`, `subsystem_cursor`, `last_run_id`, `last_agent`)—never `findings_filed_count` or vulnerability payloads.
3. **Prefer private advisory dismissal over `.fabrica/security-ignore.yml`:** On public repositories, accepted or false-positive findings MUST be suppressed by closing/dismissing the private Repository Security Advisory (keeping the `fabrica:security-finding` marker private to maintainers). `.fabrica/security-ignore.yml` is supported only for **private repositories** (where `main` is not public) and is ignored with a warning on public repositories so accepted, unfixed weaknesses are never committed to a public branch.

Every filed issue or advisory draft includes canonical footer markers (reusing [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)'s idempotency marker):

```html
<!-- fabrica:security-finding v=1 fp=3a7f9c12e4b081d2 category=injection severity=high workflow=security_review -->
<!-- fabrica:idempotency v=1 key=security-finding:3a7f9c12e4b081d2 -->
```

Before filing, the runner checks applicable suppression sources (stripping fenced code blocks before parsing markers, matching [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)):

1. **Repository Security Advisories** (`GET /repos/{owner}/{repo}/security-advisories`, public repos): any draft, published, or closed/dismissed advisory containing `fp=<16-hex>` (the primary suppression mechanism on public repositories).
2. **Repository Issues:** any open issue, any issue closed within `security_review.reopen_cooldown_days` (default `90`), or any issue permanently closed with `state_reason: "not_planned"` or labels `security-wontfix` / `false-positive` containing `fp=<16-hex>` (verified as authored by a Fabrica agent or repository maintainer to prevent untrusted spoofing).
3. **Optional ignore file (`.fabrica/security-ignore.yml` on `origin/main`, private repos only):** human-reviewed entries `{ fingerprint, reason, expires_at }` (naturally protected by `.fabrica/**` in `merge.require_human_paths`) for explicitly accepted risks on private repositories.

Deduplicated findings emit `security_review.finding_deduplicated` with `reason_code` (`existing_advisory`, `existing_issue`, `dismissed_wontfix`, `ignore_list`) and are skipped.

#### Blast-radius rate limiting

* `security_review.max_findings_per_run` (default `5`, hard ceiling `10`): caps newly filed advisories/issues per run, ordered by `verified_severity` (`critical` > `high` > `medium` > `low`).
* `security_review.max_open_findings` (default `15`): caps total open Fabrica-filed `security` issues + draft advisories so an untriaged repository never accumulates alert fatigue. The runner checks this count under lock before invoking `security_scan` and skips immediately (`security_review.skipped`, `reason_code: "open_findings_saturated"`) if already at capacity.
* Excess findings that hit either cap during filing emit `security_review.finding_rate_limited`, are not filed in that run, and **block advancement** of `last_audited_sha`, `last_completed_at`, `last_audited_tag`, and `subsystem_cursor` (while `last_attempt_at` recorded at attempt start enforces `min_interval_hours` cooldown and `security_review.completed` reports `rate_limited_count > 0`, `watermark_advanced: false`) so remaining confirmed findings are surfaced on the next run after earlier findings deduplicate or humans triage open items.

### 5. Configuration, telemetry, and fleet observability

#### Optional `.fabrica/config.yml` (`version: 1`) extensions

All fields are additive and optional, preserving full backward compatibility:

```yaml
# Optional extensions to .fabrica/config.yml (version: 1)
models:
  security_scan: null          # Inherits models.default when null
  security_verify: null        # Inherits models.review when null (cross-model family recommended)

reasoning_effort:
  security_scan: null
  security_verify: null

timeouts:
  security_scan_seconds: 900
  security_verify_seconds: 600

prompts:
  budgets:
    security_diff_bytes: 65536

security_review:
  enabled: false
  scope_mode: hybrid           # hybrid | diff | subsystem
  subsystems: []               # Empty = auto-discover sorted workspace crates/top-level dirs
  disclosure_mode: auto        # auto | advisory_only | issue_only (issue_only rejected on public repos; advisory_only rejected on private repos)
  allow_public_hardening_issues: false
  private_repo_use_issues: true # Must be true on private repos; false is rejected at validation
  redact_public_logs: true     # Omit finding-level fields from console logs on public repos
  file_uncertain_as_advisory: false
  min_severity: medium         # low | medium | high | critical
  triage_owner: null           # Optional GitHub login for filed security issues
  lock_ttl_seconds: 900
  max_candidate_findings: 15
  max_findings_per_run: 5      # Hard ceiling 10
  max_open_findings: 15
  reopen_cooldown_days: 90
  max_credits_per_run: null    # Optional cumulative credit cap across scan + verify
  schedule:
    interval_hours: 168        # Weekly; null to disable timer trigger
    min_commits_since_last_audit: 25
    min_interval_hours: 24     # Cooldown applied to all automated triggers via last_attempt_at
    on_release_tag: false
    release_tag_pattern: "^v[0-9]+\\.[0-9]+\\.[0-9]+$"
```

#### Telemetry and fleet observability (building on `#127`)

* **Open-ended workflow/stage tags:** Every NDJSON log record, OTel span/context (`fabrica.workflow=security_review`, `fabrica.stage=security_scan|security_verify`), and live fleet heartbeat (`RunnerLiveSnapshot`) sets `workflow: "security_review"`, `stage: "security_scan" | "security_verify"`, and `issue_number: null`, correlated by a per-run `workflow_run_id` UUID.
* **Fleet liveness parity:** Because `#127` already persists open-ended `workflow` and `stage` columns in `agent_fleet_state`, `/v1/fleet/agents` and the Observability Web UI ([ADR 0008](./0008-observability-web-ui-and-dashboard.md), [ADR 0009](./0009-webapp-implementation-architecture.md)) surface active security sweeps with zero breaking schema changes.
* **Baseline isolation:** Security review stages do not execute `checks.local_command` and never write to `execution_baselines` ([ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)).
* **Canonical NDJSON events (amendment to [ADR 0003](./0003-stage-prompts-contracts-observability.md)):** On public repositories with `redact_public_logs: true` (default), finding-level identifying fields marked `(private-sink only on public repos)` are omitted from `stderr`/`stdout` logs and emitted only to authenticated private telemetry sinks (`observability.telemetry_api_url`):

| Event name                             | Level  | Required event-specific fields                                                                                                                                                                                                                                   |
|----------------------------------------|--------|------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `security_review.started`              | `info` | `workflow_run_id`, `trigger`, `scope_mode`, `base_sha`, `target_sha`, `diff_truncated`, `subsystems`, `scan_model`, `verify_model`                                                                                                                               |
| `security_review.scan_completed`       | `info` | `workflow_run_id`, `candidate_count`, `filtered_invalid_location_count`, `duration_ms`, `ai_credits`                                                                                                                                                             |
| `security_review.verify_completed`     | `info` | `workflow_run_id`, `verified_count`, `confirmed_count`, `false_positive_count`, `downgraded_count`, `uncertain_count`, `verification_precision`, `duration_ms`, `ai_credits`                                                                                     |
| `security_review.finding_filed`        | `info` | `workflow_run_id`, `target_kind` (`advisory_draft` \| `issue`), plus `(private-sink only on public repos)`: `fingerprint`, `target_ref`, `severity`, `category`                                                                                                  |
| `security_review.finding_deduplicated` | `info` | `workflow_run_id`, `reason_code` (`existing_advisory` \| `existing_issue` \| `dismissed_wontfix` \| `ignore_list`), plus `(private-sink only on public repos)`: `fingerprint`                                                                                    |
| `security_review.finding_rate_limited` | `warn` | `workflow_run_id`, `cap_kind` (`max_findings_per_run` \| `max_open_findings`), plus `(private-sink only on public repos)`: `fingerprint`, `severity`                                                                                                             |
| `security_review.filing_blocked`       | `warn` | `workflow_run_id`, `reason_code` (`advisory_api_unavailable`), plus `(private-sink only on public repos)`: `fingerprint`, `severity`                                                                                                                             |
| `security_review.watermark_updated`    | `info` | `workflow_run_id`, `previous_sha`, `new_sha`, `subsystem_cursor`, `backend` (`git_ref` \| `ledger_api`)                                                                                                                                                          |
| `security_review.watermark_reset`      | `warn` | `workflow_run_id`, `previous_sha`, `new_sha`, `reason`                                                                                                                                                                                                           |
| `security_review.skipped`              | `info` | `reason_code` (`disabled` \| `not_due` \| `lock_busy` \| `already_satisfied` \| `open_findings_saturated`)                                                                                                                                                       |
| `security_review.completed`            | `info` | `workflow_run_id`, `trigger`, `diff_truncated`, `candidate_count`, `confirmed_count`, `false_positive_count`, `filed_count`, `deduplicated_count`, `rate_limited_count`, `watermark_advanced`, `verification_precision`, `total_duration_ms`, `total_ai_credits` |
| `security_review.failed`               | `warn` | `workflow_run_id`, `stage` (`preflight` \| `security_scan` \| `security_verify` \| `filing` \| `watermark`), `reason_code` (`schema_invalid` \| `timeout` \| `credit_exceeded` \| `filing_blocked` \| `lock_lost` \| `watermark_error`), `details`               |

`verification_precision` is computed as `confirmed_count / (confirmed_count + false_positive_count + downgraded_count)` (or `null` when the denominator is `0`), enabling longitudinal tracking of scanner signal quality and model-pair effectiveness.

## Alternatives considered

### Asynchronous cross-agent verification via a staging GitHub Issue or PR

We considered having Agent A post raw `security_scan` findings to a tracking GitHub Issue or draft PR so Agent B could claim and verify them asynchronously (mirroring Stage 4 peer review). We rejected this for security reviews because posting unverified vulnerability reports to a public repository issue or PR leaks potential zero-days before verification, and creating private cross-agent handoff channels adds significant GitHub/storage complexity. Running an independent cross-model `security_verify` session inside the same outer runner preserves model-family diversity and adversarial scrutiny while keeping unverified findings strictly in ephemeral local memory.

### Storing watermarks in a tracked repository file or a dedicated GitHub Issue

Committing a watermark file to `main` creates noisy automated commits that trigger CI and conflict with human pushes; storing watermarks in a GitHub Issue body pollutes the issue tracker and exposes audit cadence publicly. A dedicated orphan-rooted Git ref (`refs/fabrica/watermarks/security_review`) reuses Fabrica's proven Git-ref mechanics ([ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md)), keeps `main` clean, provides an immutable audit trail via parent-linked commits, and maps cleanly onto the optional Phase 2 Telemetry API ledger (`workflow_watermarks`) for large pools.

### Filing all confirmed findings as `needs-triage` GitHub Issues

Always opening `needs-triage` issues is simpler and avoids requesting `repository_advisories: write`, but it is unsafe on public repositories where disclosing an exploitable vulnerability in a public issue before a fix exists violates coordinated vulnerability disclosure. Defaulting public repositories to private GitHub Repository Security Advisory drafts with a strict fail-closed rule eliminates accidental public disclosure while allowing private repositories to route directly into `needs-triage` issues.

### Designing a generic DAG/YAML workflow engine first

Building a general workflow DSL before implementing a second workflow risks speculative abstractions that do not fit real operational constraints (such as renewable long-lived locks, fail-closed advisory APIs, and line-drift-resilient deduplication). Shipping `security_review` as a focused N=2 topology in Rust first gives `#129` battle-tested primitives (`WorkflowWatermarkStore`, named Git-ref locks, in-run cross-model verification, and Tier 4 scheduling) to extract cleanly.

## Consequences

### Positive

* Delivers autonomous, low-noise security hygiene that feeds verified, deduplicated findings into existing human triage (`needs-triage` or private Security Advisory drafts) without touching the central Backlog Issue autonomously.
* Enforces coordinated vulnerability disclosure by default on public repositories (`advisory_draft`, fail-closed).
* Identifies non-PR primitives to validate in production (`WorkflowWatermarkStore`, named renewable Git-ref locks, in-run cross-model verification, Tier 4 opportunistic scheduling) before sharing them.
* Measures scanner and verifier signal quality (`verification_precision`) natively in Fabrica's `#127` telemetry pipeline.

### Trade-offs and costs

* Repositories adopting private advisory filing on public repos must grant `repository_advisories: write` to participating GitHub App agent identities and enable GitHub Repository Security Advisories.
* Two-stage (`security_scan` + `security_verify`) runs consume roughly 1.5–2x the AI credits of a single-pass scan when candidate findings are present (mitigated by deterministic location pre-filtering, skipping verification on zero-finding runs, and `max_credits_per_run`).
* Because verification occurs in-run rather than across separate GitHub App identities, `security_verify` provides cross-model independence rather than cross-identity separation (acceptable because neither stage mutates GitHub directly; only the deterministic outer runner files verified findings).

## Follow-up decisions

* **Implementation stories for `security_review`:** Split implementation cleanly into vertical slices: (1) `fabrica-core` contracts (`security_review` config, `security_scan`/`security_verify` schemas, fingerprinting, `WorkflowWatermarkStore` trait), (2) `fabrica-git` / `fabrica-github` adapters (generalized named Git-ref locks with per-lock TTL clamping and CAS lease renewal, `refs/fabrica/watermarks/*` store, Repository Security Advisory draft client), and (3) `fabrica-agent` / `fabrica-runner` orchestration (`fabrica run --workflow security_review`, Tier 4 scheduling, telemetry events, `fabrica doctor` checks).
* **Composable Workflow Topologies (`#129`):** [ADR 0028](./0028-composable-workflow-topologies.md) defers a shared registry. The `security_review` descriptor is not execution evidence. Validate named locks, watermarks and Tier 4 scheduling in a running workflow before extracting common behavior.
* **Optional cross-agent security verification and automated remediation:** Future work may evaluate routing verified private advisories into private temporary forks for autonomous patch drafting once GitHub's private vulnerability reporting fork APIs and human sign-off gates are settled.
