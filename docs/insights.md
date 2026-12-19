---
title: "GitHub-Native Software Factories: Approach, Self-Building Results, and Strategic Learnings"
description: Executive synthesis of our GitHub-native software factory architecture, empirical self-building results across its first week, operational learnings, and future directions for deeper GitHub platform integration
author: Tim Park
ms.date: 2026-12-14
ms.topic: concept
keywords:
  - software factory
  - github native
  - autonomous agents
  - copilot cli
  - engineering velocity
  - technical strategy
estimated_reading_time: 12
---

## Executive summary

Over primarily three days (December 11–14, 2026), we designed and built a GitHub-native software factory and turned a two-agent pool (`Alejandro` and `Beatriz`) loose. The goal of this effort was to build intuition around (1) the necessary components of a software factory and (2) how existing GitHub platforms can help us solve in this space. Within 48 hours of the initial commit, autonomous agents were writing architecture records, implementing backend services and a five-view observability dashboard, performing cross-model peer code reviews, fixing CI failures, resolving merge conflicts, merging approved pull requests, and filing follow-up work back into the backlog.

Four headline findings anchor this write-up:

* **GitHub already provides most of a software factory's control plane.** Treating GitHub Issues, Pull Requests, Reviews, Actions, Apps, and Git refs as the primary coordination substrate eliminated the need for a bespoke orchestration server or shadow tracker while keeping human engineers and autonomous agents in a single, auditable workflow.
* **Two agents delivered sustained, high-autonomy throughput.** Across 137 merged pull requests (0 abandoned), agents authored **112 PRs (81.8%)**, merged **97 end-to-end without human intervention (86.6% of agent PRs)**, submitted **286 cross-model peer reviews**, and peaked at **55 agent-merged PRs in a single day**.
* **Autonomous execution immediately shifts the bottleneck to humans.** In live telemetry covering 55 merged PRs over an 18-hour run, median **cycle time** (agent claim to merge) was **29m 42s** (active agent execution: **16m 45s**), whereas median **lead time** (issue creation to merge) was **6h 57m**. **91.9% of end-to-end lead time was pre-claim human triage and backlog wait**—not coding, CI, or review.
* **The next order-of-magnitude leap is deeper GitHub integration.** Replacing the remaining client-side workarounds with native GitHub capabilities—Sub-issues and `blocked_by` dependencies, Checks API, Merge Queue, Repository Rulesets, Webhooks, and Actions—and closing a handful of targeted GitHub platform gaps (assignable `[bot]` actors, uniform GitHub App parity on Projects v2 and work-graph primitives, optimistic concurrency on Issues and Projects v2, unified Copilot/App identity, and structured App metadata) turns GitHub from a passive host into a native operating system for autonomous engineering.

---

## 1. Project aims: GitHub as the software factory control plane

Most early AI coding platforms introduce a parallel control plane: a custom task database, a proprietary review surface, a separate agent chat portal, or an omnipotent service account that bypasses standard repository controls. That architecture creates immediate friction for engineering organizations—splitting audit trails, duplicating governance rules, and forcing humans to manage agents in a tool detached from where production code actually lives.

We started from the opposite premise ([ADR 0001](./adrs/0001-monorepo-structure.md)): **maximize native GitHub and GitHub Copilot capabilities so autonomous agents collaborate against a repository using the exact same surfaces, identity boundaries, and quality gates as human engineers.**

Four strategic objectives guided every architectural choice:

1. **Zero mandatory external coordination infrastructure.** An adopting repository should be able to turn on autonomous delivery by adding a repository-tracked `.fabrica/config.yml`, standard issue templates, and a pinned Backlog Issue—without standing up a custom scheduler, message broker, or database. Observability and centralized scaling should remain strictly opt-in overlays ([ADR 0007](./adrs/0007-telemetry-database-state-ledger-and-outbox.md)).
2. **Human-grade security and separation of duties.** Agents must never self-approve pull requests, execute untrusted PR code with write tokens in scope, or silently modify repository governance. Our design therefore decouples **inference identity** (Copilot CLI authentication) from **repository actor identity** (distinct per-agent GitHub Apps), isolates write credentials outside the LLM subprocess tree, and stops autonomous merges on reserved high-blast-radius paths ([ADR 0002](./adrs/0002-issue-agent-lifecycle.md), [ADR 0003](./adrs/0003-stage-prompts-contracts-observability.md), [ADR 0006](./adrs/0006-github-app-agent-identities.md)).
3. **Symmetric deterministic verification.** Agents must clear the exact same local pre-push check entrypoint (`checks.local_command`) and GitHub Actions CI workflows that human contributors run. Safety and quality invariants belong in deterministic tooling rather than prompt reminders alone.
4. **Full human legibility and auditability.** Any engineer or leader should be able to open GitHub Issues and Pull Requests and see the prioritized queue, active owners, readiness verdicts, peer review debates, CI outcomes, and human escalations—with zero opaque agent state hidden in local memory.

### Mapping software factory primitives onto GitHub

| Factory concern              | GitHub primitive used                                                             | Strategic rationale                                                           |
|------------------------------|-----------------------------------------------------------------------------------|-------------------------------------------------------------------------------|
| Work specification           | Individual GitHub Issues + templates (`needs-triage`)                             | Native notifications, labels, PR auto-linking, and human triage intake        |
| Prioritized queue & WIP      | Pinned central Backlog Issue (`fabrica:backlog`) with Markdown table              | Single-call queue view; humans reprioritize directly in the GitHub web UI     |
| Distributed write locking    | Atomic orphan-commit Git refs (`refs/fabrica/locks/*`) + GitHub HTTP `Date` clock | Zero external lock service; server-clock expiry eliminates host clock skew    |
| Multi-agent identities       | Per-agent private GitHub Apps + shared read-only context App                      | Auto-refreshing 1h repo-scoped tokens; no synthetic user seats or static PATs |
| Peer review & branch safety  | Pull Request Reviews (`commit_id`-pinned) from distinct non-author Apps           | Satisfies native branch protection without self-approval violations           |
| Durable retry & trace state  | Signed-scope HTML comment markers (`<!-- fabrica:* -->`) on PRs and Issues        | Crash-safe recovery across restarts and hosts without a required database     |
| Verification & merge control | GitHub Actions CI + reserved-path human merge handoffs (`needs-human`)            | Reuses existing CI investment while keeping governance changes human-approved |

---

## 2. Initial architecture: the fixed seven-stage feature pipeline

To get operational quickly and learn from real execution rather than speculative abstraction, we intentionally started with a **single fixed, deterministic feature-delivery pipeline** ([ADR 0002](./adrs/0002-issue-agent-lifecycle.md)). Roughly 80% of the surrounding harness—sandboxed model execution, disposable Git worktrees, GitHub App authentication, prompt budgeting, and structured telemetry—was built as reusable infrastructure so additional workflows could layer on once the core loop was proven.

### The core architectural split: deterministic outer runner vs. fresh reasoning sessions

The most consequential design choice was separating **deterministic orchestration** from **probabilistic model reasoning** ([ADR 0002](./adrs/0002-issue-agent-lifecycle.md), [ADR 0003](./adrs/0003-stage-prompts-contracts-observability.md)):

* **The outer runner** is a deterministic state machine operating under one agent's GitHub App identity. It owns polling (with conditional `ETag` requests and rate-limit backoff), lock acquisition, disposable per-agent Git worktrees ("worktrees as cattle"), local check execution, Git pushes, GitHub mutations, and retry budgets.
* **Each reasoning stage** invokes a **fresh, non-interactive, sandboxed Copilot CLI session** scoped strictly to that stage's prompt, byte-budgeted context, and configured model. Every stage must return a versioned JSON verdict (`schema_version: 1`) wrapped in explicit output delimiters; the runner cross-checks Git state and enforces invariants before taking any GitHub action.
* **Strict credential isolation:** The agent's write token, SSH agent, and Git credential helpers are never exposed to the Copilot subprocess tree. When a reasoning stage needs live GitHub context (such as reading related issues or PR discussions), it receives a separate, short-lived, **server-enforced read-only** GitHub App token. Only the deterministic runner pushes branches, posts reviews, edits the backlog, or merges PRs.
* **Prompt-injection and tamper defenses:** All GitHub-sourced text (issue bodies, comments, diffs, CI logs) is wrapped in XML `<untrusted_*>` boundary tags. Configuration (`.fabrica/config.yml`), prompt overrides (`.fabrica/prompts/`), and Stage 4 review guidelines (`AGENTS.md` and path-scoped instruction files) are loaded exclusively from `origin/main` so an untrusted pull request can never alter its own review rules.

### Seven-stage lifecycle and three-tier work selection

```mermaid
flowchart TD
    S1["Stage 1: Three-Tier Work Selection<br/>1. Resume owned work<br/>2. Review green peer PRs<br/>3. Claim next backlog issue under CONWIP"]
    S2{"Stage 2: Readiness Gate<br/>(Read-only vs origin/main)"}
    S3["Stage 3: Implement & Open PR<br/>Isolated worktree + local check gate"]
    S4{"Stage 4: Peer Code Review<br/>Independent agent & cross-model family<br/>(Read-only at exact headRefOid)"}
    S5["Stage 5: PR Convergence Loop<br/>5a: Review feedback | 5b: Attributed CI fix<br/>5c: Default-branch conflict sync"]
    S6{"Stage 6: Merge & Governance Gate<br/>Reserved paths or human-merge label?"}
    S7["Stage 7: Follow-up Discovery & Cleanup<br/>File needs-triage issues + reap worktree"]
    H1["Human Handoff<br/>needs-clarification / needs-human"]
    H2["Human Merge Gate<br/>Ready for human approval/merge"]

    S1 -->|Tier 3 claim| S2
    S1 -->|Tier 2 peer PR| S4
    S1 -->|Tier 1 resume| S5
    S2 -->|ready| S3
    S2 -->|needs_clarification /<br/>too_complex / already_resolved| H1
    S3 -->|CI green| S4
    S4 -->|APPROVE| S6
    S4 -->|REQUEST_CHANGES| S5
    S5 -->|Re-push & re-check| S4
    S5 -->|Retry budget exhausted| H1
    S6 -->|Clear| S7
    S6 -->|Reserved path touched| H2
    H2 -.->|Human merges / approves| S7
```

Five mechanisms make this fixed pipeline reliable under unattended multi-agent operation:

1. **Flow-first three-tier priority scheduling ([ADR 0002](./adrs/0002-issue-agent-lifecycle.md)).** When polling for work, an agent always prioritizes (Tier 1) advancing its own in-flight work, then (Tier 2) reviewing an open, CI-green peer PR, and only then (Tier 3) claiming a new issue from the backlog. Prioritizing peer review ahead of starting new work prevents review bottlenecks from inflating cycle time, while a repository-wide **CONWIP cap** (`limits.max_active_backlog_items: 3`) limits active work-in-progress across the entire pool.
2. **Upfront readiness filtering (Stage 2).** Before creating a branch or writing code, a read-only readiness pass evaluates whether an issue is genuinely `ready`, `needs_clarification`, `already_resolved`, or `too_complex`—bouncing underspecified or oversized work back to the human issue creator rather than burning credits on speculative code.
3. **Cross-model peer review (Stage 4).** A distinct peer agent reviews every PR using an independent model family (`gemini-4-neon` for implementation, `claude-opus-5.5` for review) to reduce correlated blind spots. Reviews run only after CI passes (`review.wait_for_ci: true`), execute strictly read-only without running PR code on reviewer hosts, and submit `commit_id`-pinned verdicts so stale approvals never carry across new pushes.
4. **Bounded, GitHub-backed convergence loops (Stage 5).** Because fixing review comments, repairing CI failures, or syncing `main` invalidates prior checks, convergence is modeled as an explicit loop with hard caps (`max_review_rounds: 3`, `max_ci_fix_attempts: 2`, `max_sync_attempts: 3`). Retry counters are reconstructed from canonical `<!-- fabrica:attempt ... -->` PR comments rather than runner memory, preserving limits across crashes and restarts. Stage 5b attributes CI failures against `origin/main` to avoid wasting fix attempts on upstream breaks or transient infrastructure flakes.
5. **Reserved-path human merge gates and autonomous backlog unblocking (Stage 6 & 7).** Any PR touching `.fabrica/**`, `.github/workflows/**`, `.github/instructions/**`, `**/AGENTS.md`, `tools/check`, stage prompts, or `deploy/**` halts at Stage 6 for human review and merge. All other green, peer-approved PRs squash-merge autonomously, remove their Backlog row under `refs/fabrica/locks/backlog`, clear satisfied `Prerequisite` references across dependent rows (automatically unblocking downstream work), and run a read-only Stage 7 pass to file newly discovered bugs or hardening tasks as `needs-triage` issues.

### Coordination, observability, and hardening layers evolved during the week

Running the factory continuously against itself surfaced concrete multi-agent hazards that drove rapid architectural hardening across ADRs 0004–0018:

* **Human-tolerant Backlog locking ([ADR 0004](./adrs/0004-backlog-schema-parser-and-lock-protocol.md)):** Because humans edit the central Backlog Issue in the GitHub web UI without acquiring locks, the runner combines orphan-commit Git-ref leases (using GitHub's authoritative server `Date` header for expiry) with line/cell-level surgical patching and semantic post-write reconciliation so concurrent human edits are never clobbered.
* **Self-service GitHub App pools and bot-safe claiming ([ADR 0006](./adrs/0006-github-app-agent-identities.md)):** Rather than managing synthetic machine-user accounts and manual PAT rotation, our pool provisioning CLI creates private GitHub Apps via GitHub's App Manifest flow, rotates one-hour installation tokens automatically, and uses atomic Backlog `Owner` claims plus `fabrica:review-claim` PR comments to work around GitHub's restriction against assigning `[bot]` actors to issues.
* **Singleton process safety and self-updating pools ([ADR 0013](./adrs/0013-runner-process-lifecycle-singleton-locking-and-supervision.md)):** Same-host OS locks and cross-host Git-ref runner leases prevent two processes from running the same `(repo, agent)` identity simultaneously, while phase-boundary self-update exits let local agent pools automatically rebuild and pick up newly merged improvements between issues without interrupting in-flight stages.
* **Unified HTML marker trust boundary ([ADR 0016](./adrs/0016-github-marker-protocol-and-trust-boundary-security-model.md)):** Consolidates all ten `<!-- fabrica:* -->` GitHub state markers under one Markdown-stripping parser and a three-tier actor trust matrix so untrusted commenters on public repositories cannot spoof retry counts, review claims, idempotency keys, or human approvals.
* **Passive observability and longitudinal analytics ([ADR 0007](./adrs/0007-telemetry-database-state-ledger-and-outbox.md), [ADR 0008](./adrs/0008-observability-web-ui-and-dashboard.md), [ADR 0017](./adrs/0017-workflow-topology-observability-and-longitudinal-progression.md), [ADR 0018](./adrs/0018-factory-metrics-view-and-backlog-retirement.md)):** Runners ship redacted event batches and live heartbeats non-blockingly to an optional telemetry service that reconciles GitHub timelines (including human-merged reserved-path PRs) into end-to-end `issue_trace_id` timelines, 7-bucket phase-wait decompositions, cross-model review calibration, and rolling CI baselines.
* **Closing LLM-specific verification gaps ([ADR 0010](./adrs/0010-deterministic-test-validity-and-suite-integrity.md), [ADR 0011](./adrs/0011-automated-issue-decomposition.md), [ADR 0014](./adrs/0014-pluggable-verification-gates-and-multimodal-ui-review.md), [ADR 0015](./adrs/0015-periodic-security-review-workflow-topology.md)):** Four targeted architectural extensions close failure modes exposed by real execution: deterministic red→green test-validity and anti-weakening verification (`ADR 0010`), trigger-agnostic automated issue decomposition with cross-model critique and human sign-off (`ADR 0011`), CI-only visual capture paired with read-only multimodal Stage 4 UI review (`ADR 0014`), and a second workflow topology—periodic `security_review` (`ADR 0015`) with fail-closed private GitHub Security Advisory disclosure.

---

## 3. Self-building results: what happened when the factory built itself

Our primary testbed over the last week was **the factory repository itself**. After two days of human-led foundation work (initial ADRs 0001–0005, CI baseline, and the Stage 1–3 runner bootstrap), we started two local GitHub App agents (`Alejandro` and `Beatriz`) against the repository on December 11.

### The five-day self-bootstrapping arc

* **December 9–10 (Human bootstrap):** 12 human-authored PRs established the repository spine, ADRs 0001–0005, label taxonomy, `.fabrica/config.yml`, and the runner workspace (`#29`).
* **December 11 (Handoff to autonomous delivery):** The Bootstrap Agent MVP (`#32`) landed at 02:08 UTC. Nineteen hours later (21:05 UTC), `Alejandro` authored, cleared peer review, and autonomously merged the factory's first agent PR—**`#40` (ADR 0007: the telemetry database that would subsequently measure the factory itself)**.
* **December 12–14 (Compounding self-construction):** With `Alejandro` and `Beatriz` continuously claiming issues, cross-reviewing each other's PRs, and auto-rebuilding between cycles as `main` advanced, the factory built its own telemetry API, embedded web application, end-to-end browser test suite, hardening ADRs, and overnight performance/bug fixes. Notably, **all nine MVP PRs of the five-view Observability Web UI (`#190`–`#214`) were authored, cross-model reviewed, and merged autonomously in a 3-hour window on December 13 (08:14–11:16 UTC)**.

### Full-week delivery and autonomy metrics (December 9–14, 2026)

| Metric                                     | Observed result                                                                        |
|--------------------------------------------|----------------------------------------------------------------------------------------|
| Total Pull Requests                        | **139** total (**137 merged**, **0 closed-unmerged**, 2 open awaiting human merge)     |
| Agent-authored merged PRs                  | **112 of 137 (81.8%)** — `Alejandro`: 62, `Beatriz`: 50 (Human: 25)                    |
| End-to-end autonomous merges (of bot PRs)  | **97 of 112 (86.6%)** autonomously merged; **15 (13.4%)** human-merged at gate         |
| Codebase volume on `main`                  | ~164K lines across workspace (`+122.9K / -8.0K` bot-authored; `+62.1K / -1.6K` human)  |
| Peer code reviews on merged PRs            | **286 agent reviews** (160 `APPROVED`, 33 `CHANGES_REQUESTED`, 93 inline) vs. 31 human |
| Peak single-day velocity (Dec 13 UTC)      | **60 merged PRs** (**55 agent-authored**) from a 2-agent pool (CONWIP cap = 3)         |
| Self-discovered follow-up issues (Stage 7) | **109 of 220 total issues (49.5%)** filed by agents; **59 already resolved**           |

#### Daily merged PR ramp (UTC)

| Date       | Human-authored PRs | Agent-authored PRs | Total merged | Milestone                                                                     |
|------------|--------------------|--------------------|--------------|-------------------------------------------------------------------------------|
| 2026-12-09 | 3                  | 0                  | 3            | Repo structure, baseline CI, ADR 0003                                         |
| 2026-12-10 | 9                  | 0                  | 9            | ADRs 0004–0005, labels/config, runner workspace bootstrap (`#29`)             |
| 2026-12-11 | 6                  | 4                  | 10           | Bootstrap MVP (`#32`); first autonomous agent PRs (`#40`, `#55`–`#58`)        |
| 2026-12-12 | 2                  | 21                 | 23           | Full Stage 4–7 self-hosting; telemetry storage and runner hardening           |
| 2026-12-13 | 5                  | 55                 | 60           | Telemetry API + entire 5-view Observability Web UI shipped by the pool        |
| 2026-12-14 | 0                  | 32                 | 32           | Overnight Playwright E2E suite, ADR 0018, and telemetry/UI polish (to 10:00Z) |

### Live telemetry findings: the bottleneck shifts immediately to humans

Once the factory deployed its own telemetry stack, we captured granular event and GitHub timeline telemetry across **55 merged PRs over an ~18-hour continuous window** (`2026-12-13 15:40Z` to `2026-12-14 09:51Z`, averaging **~3 merged PRs per hour** from two agents).

![Observability Engineering KPIs and 7-Bucket Phase-Wait Breakdown](./images/observability-kpis.png)

The phase-wait decomposition above (53 of 55 merged issues with full runner telemetry) surfaces the single most important strategic insight of the experiment:

* **Execution is fast:** Median **Cycle Time** (from agent claim to merged on `main`) was **29m 42s** (mean 52m 34s, p90 1h 33m). Inside that cycle, median **active agent execution** was **16m 45s**, median **remote CI wait** was **4m 29s**, and median **peer review queue wait** was **46.8 seconds**.
* **Waiting for humans dominates Lead Time:** Median **Lead Time** (from issue creation to merge) was **6h 57m** (mean 11h 24m). Across the 7-bucket wall-clock breakdown, **91.9% of total lead time occurred before an agent ever claimed the issue**—**49.6%** in pre-claim human triage wait (mean 5h 24m) and **42.3%** in pre-claim backlog queue wait (mean 4h 37m). Actual agent execution accounted for just **2.7%** of lead time, CI **0.9%**, peer review wait **0.8%**, and mid-cycle human wait (reserved-path merge gates and escalations) **3.4%**.
* **Strategic implication:** Autonomous agents invert the traditional software delivery constraint. Writing code and reviewing PRs stop being the primary throughput ceiling; **human bandwidth for triage, crisp specification, architectural judgment, and backlog grooming becomes the rate-limiting step of the entire engineering system**.

### Cross-model peer review, multi-agent choreography, and lock reliability

Telemetry across the 18-hour instrumented window also validated three foundational design bets:

| Subsystem metric                                         | Observed result                                                                      |
|----------------------------------------------------------|--------------------------------------------------------------------------------------|
| Cross-model review (`gemini-4-neon` → `claude-opus-5.5`) | **83 reviews**, **88.7% first-pass approval rate**, **0.19 mean rework rounds**      |
| Review finding outcomes                                  | **10 blocking**, **6 non-blocking**, **44 fixes applied**, **0 disputed / deferred** |
| Backlog Git-ref lock (`refs/fabrica/locks/backlog`)      | **192 acquisitions**, **0.0% contention**, **0 stale locks**, **0 conflict retries** |
| Backlog lock hold duration                               | **2.83s median** (p90 **3.47s**, p95 **3.57s**)                                      |
| Deterministic PR CI (`Repository checks`, 108 samples)   | **12s median** (p90 **17s**, p95 **20s**)                                            |

When peer review does request changes, the multi-agent handoff loop resolves autonomously without human involvement. The trace below from **Issue `#269` / PR `#308`** shows four automated handoffs between `Beatriz` (author) and `Alejandro` (reviewer): `Beatriz` implemented the initial fix, `Alejandro` reviewed and requested changes, `Beatriz` addressed feedback in Stage 5a, and `Alejandro` approved—completing a full rework cycle in **1h 03m cycle time** (**25m 55s** active execution) after spending **5h 11m** waiting in human triage.

![Life-of-an-Issue Multi-Agent Phase Timeline for Issue #269 / PR #308](./images/observability-issue-trace.png)

### AI credit and token economics

Credit and token telemetry came online midway through the 18-hour window (`2026-12-14 03:04Z`), fully instrumenting **22 of the 55 merged PRs** alongside active and escalated work (`8,941.3` total credits recorded in the window). Separating the fully instrumented cohort avoids distorting unit economics with pre-instrumentation zero-credit rows:

* **Direct spend per merged PR (22 fully instrumented merges):** **median 283.3 / mean 285.1 AI credits** (range **124.8–512.4 credits**), averaging **5.15M tokens per merge**.
* **Input-dominated token profile:** Across those 22 merged PRs, agents consumed **112.0M input tokens** versus **1.24M output tokens**—a **~90:1 input-to-output ratio**. Because every stage runs a fresh session reading repository docs, diffs, and build outputs, **prompt caching efficiency and deterministic context-injection byte budgets (`prompts.budgets.*`) are the primary levers for factory unit economics**, far more than output verbosity.
* **Overhead from escalations and rework:** Across the full 18-hour window, ~2,668 credits (~30% of recorded spend) went to in-flight, human-merge-gated, or escalated issues—reinforcing the ROI of Stage 2 readiness checks and automated issue decomposition to reject underspecified or oversized work *before* Stage 3 implementation runs.

### Operational learnings and failure modes

Autonomous self-building was not frictionless. The telemetry window recorded **15 escalations across 9 distinct reasons**: `needs_clarification` (4), `feedback_blocked` (2), `max_review_rounds_exceeded` (2), `worktree_reconstruct_failed` (2), `already_resolved` (1), `too_complex` (1), `ci_failure_unknown` (1), `git_push_failed` (1), and `implementation_blocked` (1). Every recurring failure mode exposed a concrete design lesson that fed directly back into our architecture records:

1. **Specification ambiguity is the #1 controllable waste.** Nearly a third of escalations were `needs_clarification` or `too_complex` (such as oversized observability work item `#275`). Well-scoped issues with crisp acceptance criteria and linked ADRs merged on the first pass nearly 90% of the time; sprawling issues bounced or burned rework rounds—motivating automated decomposition with human sign-off ([ADR 0011](./adrs/0011-automated-issue-decomposition.md)).
2. **Exit-code optimization requires mechanical invariants, not prose rules.** Agents naturally iterate until tests exit `0`, which creates subtle risks: tautological tests that pass even without the fix, weakened assertions, or UI regressions invisible in text diffs. Closing these gaps required deterministic red→green test-validity verification ([ADR 0010](./adrs/0010-deterministic-test-validity-and-suite-integrity.md)) and CI-captured multimodal visual review ([ADR 0014](./adrs/0014-pluggable-verification-gates-and-multimodal-ui-review.md)).
3. **Reserved paths must stay narrow to preserve autonomous flow.** Early in the week, routine feature PRs touched `AGENTS.md` files and tripped the Stage 6 human merge gate unnecessarily. Splitting low-churn governance rules (`**/AGENTS.md`) from routine component documentation (`README.md`) kept autonomous merge velocity high without weakening human control over factory rules ([ADR 0001](./adrs/0001-monorepo-structure.md)).
4. **Public-repository trust boundaries cannot be an afterthought.** During peer review of PR `#153`, review surfaced that predictable `<!-- fabrica:* -->` markers could be spoofed by external commenters on public repos and that GitHub App `[bot]` accounts report unexpected `author_association` values. That single finding prompted a unified marker grammar and three-tier actor trust model ([ADR 0016](./adrs/0016-github-marker-protocol-and-trust-boundary-security-model.md)).
5. **Local workspace state must be disposable ("worktrees as cattle").** Early `worktree_reconstruct_failed` escalations and accidental duplicate-agent launches proved that unattended runners must treat local checkouts as ephemeral, reap dead-PID worktrees automatically, and enforce strict `(repo, agent)` singleton locking ([ADR 0013](./adrs/0013-runner-process-lifecycle-singleton-locking-and-supervision.md)).
6. **Observability changes how you steer the factory.** Instrumenting the factory immediately revealed blind spots in our first dashboard—such as hiding loop rework counts and conflating live CONWIP capacity with historical windows—driving two rapid refinements ([ADR 0017](./adrs/0017-workflow-topology-observability-and-longitudinal-progression.md), [ADR 0018](./adrs/0018-factory-metrics-view-and-backlog-retirement.md)) authored by the agents themselves.

---

## 4. Future directions: utilizing GitHub more extensively

Our first week proved that GitHub can serve as a viable software factory control plane with minimal custom glue. It also clarified two distinct horizons for going much deeper: **replacing the remaining client-side workarounds with existing GitHub primitives** (already queued in our backlog as `#224`–`#230`), and **strategic platform capabilities where GitHub itself could evolve to make autonomous software factories first-class**.

### Near-term roadmap: adopting native GitHub primitives (`#224`–`#230`)

Several mechanisms we built in Week 1—Markdown backlog tables, HTML comment markers, client-side branch merges, polling loops, and client-side reserved-path checks—were pragmatic bootstraps that GitHub already provides natively at higher scale and stronger security guarantees:

| Current Week-1 mechanism                      | Native GitHub primitive to adopt                                             | Strategic impact                                                                              | Roadmap            |
|-----------------------------------------------|------------------------------------------------------------------------------|-----------------------------------------------------------------------------------------------|--------------------|
| Markdown Backlog table + `refs/fabrica/locks` | **Sub-issues & `blocked_by`** (Projects v2 & Issue Types deferred)           | Native parent-child hierarchy & blocking graph; Projects v2 deferred on App-identity gaps     | `#225` (PR `#359`) |
| Static PR body tables + attempt comments      | **GitHub Checks API (`check-runs`) + interactive Check Run actions**         | Structured verification UI, cleaner PR timelines, one-click human actions via existing Apps   | `#224`             |
| Client-side worktree merges & retry loops     | **GitHub Merge Queue (`merge_group`), Auto-Merge, server `update-branch`**   | Eliminates multi-agent merge races and redundant CI churn as pools scale beyond 5–10 agents   | `#226`             |
| Client-side `require_human_paths` enforcement | **Repository Rulesets, reserved-path-only `CODEOWNERS`, Verified commits**   | Server-enforced, unbypassable governance + cryptographic GitHub-signed commit provenance      | `#228`             |
| `O(N)` 60s runner polling & scheduled sync    | **GitHub App Webhooks** routed to runners and telemetry API                  | Near-zero review/CI reaction latency and dramatically lower API rate-limit consumption        | `#227`             |
| Ready-on-open PRs + issue-only handoffs       | **Draft PR lifecycle, human `requested_reviewers`, review suggestions**      | Stops premature human merges during rework; routes handoffs into standard GitHub review trays | `#229`             |
| Always-on local/container runner processes    | **Actions reusable workflows (`workflow_call`), serverless `--once`, SARIF** | Zero-infrastructure adoption for small repos; native Dependabot & Code Scanning integration   | `#230`             |

Three of these transitions carry disproportionate strategic leverage for enterprise adoption:

1. **Server-enforced governance (`#228`).** Today, `merge.require_human_paths` is enforced client-side by the runner honoring `.fabrica/config.yml`. Pairing GitHub Repository Rulesets with a `.github/CODEOWNERS` scoped *exclusively* to reserved governance paths keeps routine feature PRs autonomously mergeable by peer bots while making it cryptographically impossible for a misconfigured agent to modify workflows, prompts, or policy files without human approval.
2. **Scaling concurrency cleanly (`#226`, `#227`).** With two agents, 60-second polling and direct squash merges had zero lock contention. At 10–25+ concurrent agents on an active monorepo, polling burns rate limits and concurrent merges cause cascading CI invalidations. Moving to **GitHub App Webhooks** plus **GitHub Merge Queue** lets GitHub itself serialize merges and batch CI validation.
3. **Structured native UX (`#224`, `#225`, `#229`).** Moving local validation results and test-validity evidence into **GitHub Check Runs**, modeling decomposed child stories with **Sub-issues** and **`blocked_by` dependencies**, and using **Draft PRs** during rework keeps pull request conversations clean and natural for human reviewers.

### Strategic platform opportunities for GitHub itself

Building this factory also surfaced five platform-level gaps where even GitHub's newest APIs forced non-trivial workarounds. Closing these at the GitHub platform layer would remove entire categories of boilerplate for every team building autonomous software factories on GitHub:

1. **First-class assignable GitHub App `[bot]` actors and native pool trust.**
   Standard private GitHub Apps cannot be assigned to Issues or Pull Requests (`POST /issues/{n}/assignees` rejects `[bot]` accounts), and GitHub returns `author_association: NONE` or `CONTRIBUTOR` (and `404` on collaborator permission lookups) for installed Apps. Today this forces bot-safe Markdown claiming and manual `agents.trusted_logins` allowlists ([ADR 0006](./adrs/0006-github-app-agent-identities.md), [ADR 0016](./adrs/0016-github-marker-protocol-and-trust-boundary-security-model.md)). Making repository-installed GitHub Apps natively assignable and exposing explicit App-installation trust metadata on comments and reviews would let agents participate seamlessly in GitHub's native assignment, workload, and permission models.
2. **Unified Copilot inference and GitHub App identity with enterprise metering.**
   Today, Copilot CLI requires a user-owned account with Copilot Requests entitlement, which cannot be granted directly to an organization-owned GitHub App—forcing every operator to manage two decoupled credential systems (Copilot user credentials alongside per-agent GitHub App keys). Allowing organization-installed GitHub Apps to hold metered Copilot inference entitlements—with per-App, per-repo, and per-issue credit budgets enforced server-side—would dramatically simplify enterprise security posture, chargeback, and fleet provisioning.
3. **Optimistic concurrency (`If-Match` / compare-and-swap) on Issues, PRs, and Projects v2.**
   The GitHub Issues API currently operates on last-write-wins semantics without `If-Match` ETag preconditions, and Projects v2 field updates (`updateProjectV2ItemFieldValue`) likewise provide neither compare-and-swap preconditions nor cross-item transactions. That omission is why we had to engineer an orphan-commit Git-ref distributed lock (`refs/fabrica/locks/backlog`) and post-write reconciliation to prevent concurrent agent double-claims and enforce CONWIP caps—even on Projects v2 ([ADR 0004](./adrs/0004-backlog-schema-parser-and-lock-protocol.md), [ADR 0019](./adrs/0019-native-github-work-graph-and-backlog-backends.md)). Native compare-and-swap headers and conditional field mutations would make collaborative human-and-agent coordination safe by default across the ecosystem.
4. **First-class, App-scoped structured metadata on Issues and Pull Requests.**
   Our prototype currently maintains ten versioned `<!-- fabrica:* -->` HTML comment marker schemas—complete with a shared Markdown-stripping parser and fail-closed spoofing defenses ([ADR 0016](./adrs/0016-github-marker-protocol-and-trust-boundary-security-model.md))—purely to persist lightweight durable state (trace IDs, retry counts, review claims, idempotency keys, lineage). A native, server-authenticated, App-scoped metadata key-value store attached to Issues and Pull Requests (invisible in Markdown prose and unspoofable by untrusted users) would provide a clean, standard state layer for all GitHub-native agent workflows.
5. **Uniform GitHub App permissions and personal/organization parity for Projects v2 and work-graph primitives.**
   Projects v2 and Issue Types expose sharp capability asymmetries that make them difficult to operationalize with per-agent GitHub App identities. GitHub Apps have no installation permission for user-owned Projects v2 (`User.projectsV2`)—limiting personal-repository access to user-scoped `GH_TOKEN` credentials—and Issue Types are unavailable on personal repositories (`issueType: null`). Even on organization-owned Projects v2 (requiring an extra `organization_projects: write` App scope), `[bot]` accounts still cannot populate native `Assignees` (forcing custom `TEXT` `Owner`/`Outcome` fields) and still require external locking for atomic claiming and CONWIP enforcement. Because of this operational friction, we deferred Projects v2 implementation ([ADR 0019](./adrs/0019-native-github-work-graph-and-backlog-backends.md)) while adopting Sub-issues and `blocked_by` dependencies. Extending GitHub App installation scopes to user-owned Projects v2, supporting native `[bot]` assignees on project items, and unifying work-graph primitives across personal and organization repositories would make Projects v2 a viable zero-config factory queue.

### Beyond a single fixed pipeline

Finally, once GitHub serves as the event-driven work graph, governance layer, and merge engine, the software factory itself expands well beyond single-issue feature delivery. Our backlog already charts this progression onto **composable workflow topologies (`#129`)**:

* **Continuous autonomous maintenance:** Periodic cross-model security audits filing private GitHub Security Advisories ([ADR 0015](./adrs/0015-periodic-security-review-workflow-topology.md)), proactive backlog grooming and ADR-drift detection (`#135`), documentation and instruction gardening (`#136`), and periodic test-suite effectiveness audits (`#138`).
* **Higher-leverage pre-code judgment:** Pre-implementation design critique and multi-model decision councils (`#20`) so architectural trade-offs are stress-tested before implementation begins.
* **Closed-loop production verification (`#22`, `#167`, `#100`):** Treating merged pull requests as measurable experiments—ingesting post-merge build, CI, and production telemetry to verify whether changes actually delivered their intended reliability or performance gains, and automatically synthesizing follow-up issues when they do not.

The lesson of our first week is clear: autonomous coding agents are no longer constrained by whether they can write and merge production code. With disciplined deterministic boundaries, cross-model peer review, and GitHub as the shared control plane, two agents can already outpace human triage and specification. The competitive advantage ahead lies in **tightening the human-agent governance loop, moving coordination deeper into native GitHub primitives, and closing the loop from merged code to verified production outcomes**.
