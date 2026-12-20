---
title: "ADR 0002: Issue Agent Core Lifecycle"
description: Defines the seven-stage state machine, outer runner architecture, peer-pool code review, three-tier work selection, concurrency-safe backlog edits, and repository configuration for the Fabrica Issue Agent
author: Tim Park
ms.date: 2026-12-16
ms.topic: concept
subsystems:
  - agent
  - backlog
  - config
keywords:
  - adr
  - issue agent
  - lifecycle
  - state machine
  - github copilot cli
  - backlog
  - code review
estimated_reading_time: 14
---

## Decision summary

* Status: Accepted (2026-12-09); amended 2026-12-10 to add deterministic pre-push local checks, CI-before-review gating, reserved-path human merge gates, CI failure attribution, expanded readiness verdicts, cross-model diversity and optional multi-approval review, and repo-wide CONWIP and rate-limit controls; amended 2026-12-11 to raise the Stage 4 review signal bar, supply prior PR review threads to Stage 4, fold `non_blocking` findings into the review summary body on `APPROVE`, and bound all Stage 5a feedback cycles against `limits.max_review_rounds`; amended 2026-12-11 by [ADR 0006](./0006-github-app-agent-identities.md) (per-agent GitHub App identities and bot-safe claiming); amended 2026-12-12 to add bounded Stage 1 closed-row backlog reconciliation before Tier 3 CONWIP enforcement and to allow an authorized human `APPROVED` review pinned to the exact PR `headRefOid` to satisfy the Stage 6 human merge gate (with manual-merge fallback for `.github/workflows/**` permission limits); amended 2026-12-12 to codify worktree-as-cattle per-agent namespacing, untracked owner/PID metadata, and fail-safe reaping of dead/orphaned Fabrica worktrees; amended 2026-12-12 to classify same-agent, same-PID, different-`run_id` worktree metadata as `dead_pid` during cattle reaping; amended 2026-12-12 by [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) (adds pre-push test-validity and test-suite integrity verification to Stages 3 and 5 and extends `.fabrica/config.yml`); amended 2026-12-12 by [ADR 0011](./0011-automated-issue-decomposition.md) (adds optional automated issue decomposition on Stage 2 `too_complex` and `needs-decomposition`, extends `.fabrica/config.yml`, and adds `needs-decomposition` to the label taxonomy); amended 2026-12-13 by [ADR 0013](./0013-runner-process-lifecycle-singleton-locking-and-supervision.md) (codifies same-host and cross-host `(repo, agent)` singleton locking, canonical exit codes `0`/`1`/`75`/`78`, and phase-boundary self-update exits); amended 2026-12-13 by [ADR 0014](./0014-pluggable-verification-gates-and-multimodal-ui-review.md) (adds optional read-only Stage 4 visual review `review.visual` and `models.visual_review` to `.fabrica/config.yml` and the Stage 4 lifecycle); amended 2026-12-12 by [ADR 0015](./0015-periodic-security-review-workflow-topology.md) (adds optional Tier 4 opportunistic workflow scheduling, `fabrica run --workflow security_review`, and `.fabrica/config.yml` `security_review` extensions); amended 2026-12-13 by [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) (adds optional `agents.trusted_logins` / `FABRICA_TRUSTED_AGENT_LOGINS` / `--trusted-agent-login` pool trust configuration to `.fabrica/config.yml`); amended 2026-12-13 to generalize default-branch resolution beyond hardcoded `main` (GitHub API `default_branch` / local `origin/HEAD` auto-detection with fallback to `main`); amended 2026-12-14 by [ADR 0019](./0019-native-github-work-graph-and-backlog-backends.md) (extends `.fabrica/config.yml` `backlog` configuration with `backend`, `dependency_source`, `project_v2`, and `issue_types`, and evaluates native `blocked_by` dependencies in Stage 1 Tier 3); amended 2026-12-14 to add bounded deterministic transient crash retries (`limits.max_local_flake_retries`) in the pre-push local gate and no-commit `CiFixStatus::TransientFlake` recovery in `ci_fix`; amended 2026-12-15 by [ADR 0020](./0020-native-github-checks-api-and-unified-ci-gating.md) (extends `.fabrica/config.yml` `checks` with `github_check_runs` and `include_commit_statuses`, publishes native `fabrica/*` Check Runs across Stages 3–6 with self-exclusion, and unifies Stage 1/4/5b/6 CI gating across Check Runs and legacy Commit Statuses); amended 2026-12-15 by [ADR 0021](./0021-server-enforced-governance-rulesets-and-scoped-codeowners.md) (pairs client-side `merge.require_human_paths` with server-enforced scoped `.github/CODEOWNERS` parity, adds `.github/CODEOWNERS` to default reserved paths, and mandates server-enforced parity and Ruleset verification without `advisory`/`off` opt-out modes); amended 2026-12-15 by [ADR 0022](./0022-native-pull-request-ergonomics.md) (adds native Draft PR lifecycle transitions across Stages 1, 3, 5, and 6, best-effort human `requested_reviewers` on Stage 6a handoffs and Stage 4/5 PR escalations, and `.fabrica/config.yml` `review` configuration extensions while keeping `needs-review` authoritative for Stage 1 Tier 2 discovery); amended 2026-12-16 by [ADR 0023](./0023-native-merge-and-branch-updates.md) (adds opt-in server-side branch updates, auto-merge and Merge Queue with author-owned Stage 1 recovery and confirmed-merge completion); amended 2026-12-17 by [ADR 0025](./0025-peer-finding-verification.md) (independent Stage 4 verification of prior blocking findings); amended 2026-12-17 by [ADR 0026](./0026-concurrent-agent-execution-and-deterministic-reconciliation.md); amended 2026-12-17 by [ADR 0027](./0027-trusted-peer-re-review.md); amended 2026-12-18 by [ADR 0030](./0030-paired-hold-release.md); amended 2026-12-18 by [ADR 0034](./0034-stage7-open-work.md); amended 2026-12-18 by [ADR 0035](./0035-subsystem-aware-backlog-selection.md); amended 2026-12-19 by [ADR 0038](./0038-stale-human-handoffs.md); amended 2026-12-19 by [ADR 0039](./0039-workflow-push-preflight.md).
* Subsystems: `agent`, `backlog`, `config`
* An Issue Agent operates as a deterministic outer state-machine runner using a single per-agent `GH_TOKEN` identity. It owns polling, work claiming, ephemeral Git worktrees (treated as disposable cattle namespaced per agent under `<worktree_base>/<sanitized-agent-login>/` with untracked owner/PID metadata and fail-safe reaping of dead/orphaned Fabrica worktrees), deterministic local verification (`checks.local_command`), `gh` CLI mutations, and GitHub-backed retry budgets, while invoking fresh, stage-scoped GitHub Copilot CLI (`copilot`) sessions for each reasoning stage.
* The lifecycle follows seven stages: Identify and Claim Work, Assess Readiness (supporting `ready`, `needs_clarification`, `already_resolved`, and `too_complex` verdicts), Implement and Open PR, Peer Code Review, PR Convergence Loop (feedback, attributed CI failure handling, and default-branch sync), Merge and Backlog Update (guarded by a human reserved-path merge gate), and Follow-up Discovery and Cleanup.
* Stage 1 uses a three-tier priority order to select work: (1) resume or advance actionable owned work, (2) claim an open peer PR awaiting review (`needs-review` where `author != @me` and CI is green when `review.wait_for_ci` is enabled), and (3) claim the next eligible issue from the central Backlog Issue subject to per-agent and repo-wide CONWIP caps (`limits.max_active_backlog_items`).
* Stage 4 (Peer Code Review) is executed asynchronously by one or more independent peer agents (`review.required_approvals`, default `1`) from the agent pool using their own `GH_TOKEN` identities, while the authoring agent retains ownership of the issue and PR across Stages 5 through 7, mirroring human engineering workflows and staying compatible with strict branch protection rules. Cross-model family diversity between `implementation` and `review` is an explicit principle checked at runner startup.
* Issue Agents update the central Backlog Issue directly when claiming, releasing, or closing work, protected by an atomic short-TTL Git-ref lock (`refs/fabrica/locks/backlog`), surgical row patching, and post-write verification.
* Retry counters (`review_rounds`, `ci_fix_attempts`, `sync_attempts`) are derived from GitHub PR state rather than runner memory so retry limits remain enforced across restarts and peer review round-trips.
* Target repository metadata, Backlog Issue discovery, deterministic local check command (`./tools/check`), per-stage models, review/merge policies, polling intervals, and retry/CONWIP caps live in a repository-tracked `.fabrica/config.yml` file with local CLI flag and environment variable overrides. Clarifications, escalations, reserved-path merge handoffs, and follow-up triage issues route back to the issue creator (with a timeline fallback when an issue was filed by an agent) rather than a static human roster.

## Context

[ADR 0001](./0001-monorepo-structure.md) established the minimal Fabrica monorepo, GitHub Issues backlog concept, decoupled `gh` CLI identity model, and lean devcontainer. To turn that foundation into a working software factory, we need an explicit operational contract for the primary autonomous worker: the Issue Agent.

An Issue Agent must operate unattended across long-running loops, potentially alongside other concurrent Issue Agents and human contributors. Four operational risks drive this design:

* Claim and backlog races when multiple agents poll the same prioritized queue concurrently
* Context drift, confirmation bias, and GitHub self-approval blocks if one continuous agent session both authors and reviews its own pull request
* Non-linear pull request convergence, because addressing review comments, fixing CI failures, or merging the default branch creates new commits that invalidate prior CI checks and potentially stale review approvals
* Infinite retry loops on flaky checks, a broken default branch, or underspecified issues without explicit readiness gates, retry budgets, and human escalation paths

## Decisions

### 1. Deterministic outer runner with stage-scoped Copilot CLI sessions

The Issue Agent splits responsibilities cleanly between deterministic orchestration and language-model reasoning:

* The outer runner (a deterministic state machine) executes three-tier polling, startup resume checks, claim verification, lock acquisition, Git worktree creation and cleanup, `gh` CLI queries and mutations, and GitHub-backed retry tracking under the agent's own `GH_TOKEN`.
* Each reasoning step invokes a fresh, non-interactive GitHub Copilot CLI (`copilot`) session scoped to that stage's prompt, repository view, and configured model.

Running fresh sessions per stage eliminates cross-stage context rot, lets repositories assign specialized models per stage (for example, a reasoning-heavy model for readiness assessment or code review and a coding-focused model for implementation), keeps retry ceilings strictly enforced outside the model, and allows crash recovery from GitHub state alone.

### 2. Discovery and configuration via `.fabrica/config.yml` with local overrides

Adopting repositories declare shared factory settings in a repository-tracked `.fabrica/config.yml` file on the repository's default branch. Agent instances load this file at startup (and refresh it from `origin/<default>` before each new work item) and apply local environment variable or CLI flag overrides for runtime-specific settings such as target repository, agent token, worktree location, or model overrides.

```yaml
# .fabrica/config.yml
version: 1

repo: owner/name # Optional; defaults to local git origin / gh repo view

backlog:
  label: fabrica:backlog # Used to locate the open central Backlog Issue
  issue: null           # Optional explicit issue number; overrides label lookup

models:
  default: gpt-6.3-astra
  readiness: null           # Inherits default when null
  implementation: null
  review: gemini-4-neon     # Overrides default for code review
  feedback: null
  ci_fix: null
  conflict_resolution: null
  followup: null

polling:
  interval_seconds: 60
  ci_poll_interval_seconds: 30
  ci_timeout_seconds: 1800
  review_claim_timeout_seconds: 2100 # Five minutes beyond the default Stage 4 review timeout

checks:
  local_command: ./tools/check # Deterministic local verification gate run before pushing (null to disable)
  local_timeout_seconds: 300

review:
  wait_for_ci: true            # Require PR CI checks to pass on headRefOid before Stage 4 claims the PR
  required_approvals: 1        # Distinct non-author peer approvals required before merge (1 or 2)

limits:
  max_active_issues_per_agent: 1
  max_active_backlog_items: 3  # Repo-wide CONWIP cap across all agents (checked in Stage 1 Tier 3)
  max_local_fix_attempts: 2    # Local worktree fix loops when checks.local_command fails before push
  max_local_flake_retries: 1   # Bounded deterministic retries on transient host/runtime crashes in checks.local_command (0 disables)
  max_review_rounds: 3
  max_ci_fix_attempts: 2       # Reduced from 3 because checks.local_command catches local failures pre-push
  max_ci_infra_reruns: 2       # Bounded gh run rerun --failed attempts for classified infra flakes
  max_sync_attempts: 3

locks:
  backlog_ttl_seconds: 60
  max_acquire_attempts: 5

merge:
  strategy: squash # squash | merge | rebase
  delete_branch: true
  require_human_paths:         # Reserved paths that stop before auto-merge and require human sign-off
    - .fabrica/**
    - .github/workflows/**
```

Discovery rules resolve in strict precedence order (CLI flags, then environment variables, then `.fabrica/config.yml`, then built-in defaults):

* Target repository: resolved from `--repo` or `FABRICA_REPO`, then `.fabrica/config.yml` `repo`, then the local clone's `origin` remote via `gh repo view --json nameWithOwner`.
* Default branch (`<default>` / `{{base_branch}}`): resolved authoritatively from GitHub (`GET /repos/{owner}/{repo}` `default_branch`) when online, falling back to local `refs/remotes/origin/HEAD` auto-detection (`git symbolic-ref --quiet refs/remotes/origin/HEAD`, stripping `refs/remotes/origin/`), and finally `"main"` when neither is available. If startup preflight initially loads `.fabrica/config.yml` from a local fallback branch and GitHub reports a different authoritative default branch (for example `master` or `trunk`), the runner reloads `.fabrica/config.yml` from `origin/<default>` before proceeding.
* Central Backlog Issue: resolved from `backlog.issue` when set; otherwise discovered with `gh issue list --label <backlog.label> --state open --json number`. If zero or multiple open issues match when no explicit number is configured, the runner logs a fatal configuration error rather than guessing.
* Human routing: clarifications and complexity bounces (Stage 2), escalations (Stage 5), reserved-path merge handoffs (Stage 6), and follow-up triage issues (Stage 7) are assigned to the issue creator (`issue.author`, or the completed parent issue's creator for Stage 7 follow-ups) rather than a static list in `.fabrica/config.yml`. If that creator is an agent or bot account (for example, a previously triaged Stage 7 follow-up), the runner inspects the issue timeline and assigns the human who removed `needs-triage`, falling back to the central Backlog Issue's creator and finally leaving the issue unassigned under its `needs-*` label if no human account is found.
* Decoupled peer identities: Copilot CLI credentials remain separate from repository actor credentials per [ADR 0001](./0001-monorepo-structure.md). Each Issue Agent instance runs with a single per-agent `GH_TOKEN` (for example, a pool of distinct identities such as `adam`, `betty`, `charlie`, `dale`, and `edith`). No runner holds another agent's token, and no tokens are stored in `.fabrica/config.yml`.
* Per-stage models and cross-model diversity: resolved from stage-specific environment overrides (`FABRICA_MODEL_<STAGE>`), then `FABRICA_MODEL`, then `models.<stage>`, then `models.default`. Fabrica treats cross-model family diversity between authoring (`implementation`) and reviewing (`review`) as an explicit quality principle to reduce correlated blind spots (for example pairing a GPT implementation model with a Gemini review model). At startup and config refresh, the runner checks the resolved model families for `implementation` and `review` and logs a warning if both resolve to the same model family.
* Deterministic local verification command: `checks.local_command` links the repository's developer-runnable validation entrypoint (such as `./tools/check` in this repository) into the runner so human contributors and autonomous agents execute the exact same deterministic gate before pushing.
* GitHub API rate-limit hygiene: all runner `gh` polling loops use conditional requests (`ETag` / `If-None-Match` so `304 Not Modified` polls do not burn primary API quota) and inspect `X-RateLimit-Remaining`, `X-RateLimit-Reset`, and `Retry-After` response headers, applying adaptive backoff with randomized jitter before primary or secondary rate limits are exhausted.

### 3. Direct Backlog Issue edits with atomic Git-ref locking

Building on the GitHub Issues backlog model in [ADR 0001](./0001-monorepo-structure.md), Issue Agents update the central Backlog Issue table directly during claiming (Stage 1), clarification release or escalation (Stages 2 and 5), and completion (Stage 6) so adopting repositories do not have to deploy or maintain a separate GitHub Actions synchronization workflow.

The central Backlog Issue table adds an explicit `Owner` column so agents and humans can inspect active claims in one view:

```markdown
| #  | Work item                                | Subsystems       | Owner       | Outcome                                                                       | Prerequisite |
|----|------------------------------------------|------------------|-------------|-------------------------------------------------------------------------------|--------------|
| 84 | #84 Mutual fund NAV release verification | `service`, `cli` |             | Ready for implementation                                                      | None         |
| 85 | #85 Publish NAV verification metrics     | `service`        | `@agent-01` | In progress: PR #112 open                                                     | #84          |
```

Because the GitHub Issues API replaces issue bodies on a last-write-wins basis without compare-and-swap headers, every agent write to the central Backlog Issue follows a four-step concurrency protocol:

1. Acquire a short-TTL lease ref at `refs/fabrica/locks/backlog` using `gh api` (`POST /repos/{owner}/{repo}/git/refs`) pointing to a lightweight commit (reusing the resolved default branch's tree so no files change) whose message records the agent identity and UTC expiry timestamp (`backlog_ttl_seconds`). GitHub rejects concurrent creation atomically with HTTP `422`.
2. If the lock exists, inspect the lock commit's expiry. While unexpired, back off with randomized jitter up to `locks.max_acquire_attempts`. If expired (indicating a crashed holder), delete the stale ref and retry acquisition.
3. While holding the lock, fetch the latest Backlog Issue body, apply a surgical transformation touching only the target row (and dependent `Prerequisite` cells on completion) while preserving row order and all unrelated text verbatim, and submit `gh issue edit <backlog> --body`.
4. Re-read the Backlog Issue to confirm the intended mutation persisted (handling the rare case of a simultaneous human UI edit by re-applying once if overwritten), then delete `refs/fabrica/locks/backlog` only if it still points to the agent's own lock commit SHA.

### 4. Seven-stage Issue Agent lifecycle

Each agent in the pool runs a continuous state machine driven by three-tier work selection in Stage 1, peer-claimed code review in Stage 4, and GitHub-backed retry limits with deterministic cleanup on every exit path:

```text
                       +-----------------------------------+
                       | 1. Identify & Claim Work          |<----------------------+
                       |  Tier 1: Actionable owned work    |                       |
                       |  Tier 2: Peer PR (needs-review    |                       |
                       |          + CI green if enabled)   |                       |
                       |  Tier 3: Next backlog issue       |                       |
                       |          (within CONWIP cap)      |                       |
                       +---+-------------+-------------+---+                       |
                           |             |             |                           |
      Tier 2: peer PR      |   no work   |             | Tier 3: new issue         |
      (author != @me)      |   -> sleep  |             v                           |
            |              |   & retry   |   +---------+-------------+             |
            v              |             |   | 2. Assess Readiness   +--> clarif.  |
   +--------+------------+ |             |   | (clean base + thread) |    resolved |
   | 4. Peer Code Review | |             |   +---------+-------------+    or too   |
   | (fresh checkout +   | |             |             | ready            complex -+
   |  peer GH_TOKEN;     | |             |             v                           |
   |  post review, clear | |             |   +---------+-------------+             |
   |  needs-review when  | |             |   | 3. Implement, Verify  |             |
   |  approvals met &    | |             |   |    & Open PR          |             |
   |  unassign PR)       | |             |   | (worktree, local      |             |
   +--------+------------+ |             |   |  check gate, push, PR |             |
            |              |             |   |  + needs-review)      +-------------+
            +--------------|-------------|---+-----------------------+ (author free
                           |             |                              for Tier 2)|
            Tier 1: author |             | (Tier 1 also resumes                    |
            PR actionable  |             |  own Stage 2/3/4/5)                     |
            (needs-review  |             |                                         |
             cleared or    |             v                                         |
             CI failed)    |   +---------+-----------------+  retry budget         |
                           +-->| 5. PR Convergence Loop    |  exceeded /           |
                               |  5a. Assess & Fix Feedback|  unknown CI break     |
                               |      (local gate, push,   +--> needs-human,       |
                               |       needs-review -> 1)  |    unassign, clear    |
                               |  5b. Attribute & Fix CI   |    backlog, cleanup --+
                               |  5c. Sync base if needed  |                       |
                               +-------------+-------------+                       |
                                             | approved + CI green + mergeable     |
                                             v                                     |
                               +-------------+-------------+  reserved path or     |
                               | 6. Merge & Backlog Update |  require-human-merge  |
                               | (reserved-path gate; else +--> needs-human,       |
                               |  merge PR, close issue,   |    handoff summary,   |
                               |  update backlog & deps)   |    cleanup -----------+
                               +-------------+-------------+                       |
                                             | merged                              |
                                             v                                     |
                               +-------------+-------------+                       |
                               | 7. Follow-up & Cleanup    |                       |
                               | (file triage & convention |                       |
                               |  issues, remove worktree) +-----------------------+
                               +---------------------------+
```

#### Stage 1: Identify and claim work

Every poll cycle evaluates work in a strict three-tier priority order so active work finishes before new work begins and peer reviews stay responsive without deadlocking the pool. All polling queries use conditional requests (`ETag` / `If-None-Match`) and respect GitHub rate-limit headers (`X-RateLimit-Remaining`, `Retry-After`) with jittered backoff:

1. Tier 1 (Resume or advance actionable owned work): The runner inspects GitHub state for work already assigned to `@me` (excluding items labeled `needs-clarification` or `needs-human`):
   * Interrupted peer review: An open PR labeled `needs-review` where `author != @me` and `@me` is assigned on the PR resumes Stage 4 immediately.
   * Owned issue without an open PR: An open issue assigned to `@me` with no linked open PR resumes Stage 2 or Stage 3.
   * Actionable authored PR: An open issue assigned to `@me` whose linked PR is ready for author action resumes Stage 5 (or Stage 6 if already approved by `review.required_approvals` peers, green, and mergeable). An authored PR is actionable when `needs-review` is absent (for example, peers completed Stage 4 with `APPROVE` or `REQUEST_CHANGES`), or when CI checks have failed on the current head SHA. When the authored PR is awaiting CI completion or peer review (`needs-review` is present and CI is not failing), Tier 1 skips it so the agent does not block idle and can service Tier 2 peer reviews.
   * Worktree reconstruction and cattle reaping: GitHub (not local disk) is the source of truth; unpushed local state left behind in an orphaned worktree after a crash, reboot, or `SIGKILL` is discarded as disposable cattle rather than reconciled. Ephemeral worktrees are namespaced per agent under `<worktree_base>/<sanitized-agent-login>/`, and Fabrica persists owner metadata (`agent`, `pid`, `run_id`, `worktree_path`, `branch`, `issue_number`, `created_at`) outside the tracked working tree under `<git-common-dir>/fabrica-worktrees/` (with `<git-dir>/fabrica-holder` for peer diagnostics), removing it on normal worktree disposal. On startup, the runner reaps its own dead/orphaned Fabrica worktrees (`dead_pid` or `missing_directory`) and runs `git worktree prune`. When resuming an owned PR or branch (`reconstruct_remote_pr_worktree`) or starting Stage 3 (`create_feature_worktree`), the runner reaps any dead/orphaned Fabrica-owned worktree (same agent or dead sibling agent on a shared clone) holding the target branch, deletes its stale local branch, emits `worktree.reaped` telemetry, and creates a fresh local worktree (`git fetch` and `git worktree add`). PID liveness checks are fail-safe (indeterminate errors or `EPERM` are treated as alive), except that owner metadata matching the current agent login and current process PID with a different `run_id` is classified as `dead_pid` before probing OS liveness (covering container restarts that reuse PID 1 across runs), while different-agent records sharing the same PID remain fail-safe (treated as alive); live sibling-agent worktrees (live PID), same-run worktrees, unmanaged/human worktrees or branches, and the main repository root are never deleted (returning a conflict error instead).
2. Tier 2 (Claim an open peer PR for code review): If Tier 1 yields no actionable work, the runner queries open PRs carrying `needs-review` (excluding `needs-human`) where `author != @me` and either no PR assignee is set or an existing PR assignee's claim has exceeded `polling.review_claim_timeout_seconds` without a submitted review.
   * Cheap verification before review (`review.wait_for_ci`): When `review.wait_for_ci` is `true` (default), Tier 2 skips any PR whose required CI checks on the current `headRefOid` are still pending or failing (treating repositories with zero configured checks as passing). Sequencing cheap deterministic checks (local `checks.local_command` and CI) ahead of Stage 4 prevents peer agents from spending `review` tokens on lint or test failures and eliminates the race between Stage 4 review and Stage 5b CI fixes.
   * Multi-approval eligibility (`review.required_approvals`): When `review.required_approvals > 1`, Tier 2 skips PRs for which `@me` has already submitted an active `APPROVE` review on the current `headRefOid` so each required approval comes from a distinct non-author peer.
   * Re-review ([ADR 0027](./0027-trusted-peer-re-review.md)): An earlier pool change request does not reserve an open slot for its author. An eligible allowlisted peer can verify fixes on a new head. The original reviewer remains eligible at quorum.
   * Ownership separation: Issue assignment remains with the author (matching the Backlog Issue `Owner` column), while PR assignment acts exclusively as the temporary Stage 4 review claim. This prevents Stage 1 resume collisions between author and reviewer.
   * Claim protocol: The candidate reviewer assigns itself to the PR (`gh pr edit <pr> --add-assignee @me`), pauses for a short randomized jitter, and verifies sole PR assignment via the PR's assignment timeline (unassigning itself and trying the next candidate if an earlier peer claimed first). If replacing a timed-out reviewer, the runner removes the stale assignee first. Upon confirming the claim, the runner enters Stage 4.
3. Tier 3 (Claim a new backlog issue): Only when Tier 1 and Tier 2 yield no work and the agent owns fewer than `limits.max_active_issues_per_agent` open issues, the runner fetches the central Backlog Issue. Before enforcing the repo-wide CONWIP ceiling, the runner performs a bounded reconciliation pass (at most 3 rows per poll cycle) over any valid backlog rows whose linked GitHub issue is `CLOSED` with `state_reason` `COMPLETED` or legacy `null` (for example after a human merges a `Ready for human merge: PR #<pr>` handoff or closes an escalated `Needs human` issue): each candidate is re-verified uncached to guard against active-agent races or `NOT_PLANNED`/`DUPLICATE` closures, cleaned up idempotently under `refs/fabrica/locks/backlog` using the Stage 6 completion mutation (removing the closed row, clearing downstream `Prerequisite` references, and unblocking dependent `Outcome` cells), logged via `backlog.reconciled`, and followed by a single rescan when any row was reconciled so freed CONWIP slots and newly unblocked rows take effect immediately. Next, the runner enforces the repo-wide CONWIP ceiling (`limits.max_active_backlog_items`): if the number of backlog rows with a non-empty `Owner` (or active agent-authored open PRs) is already at or above `limits.max_active_backlog_items`, the runner skips Tier 3 so concurrent agents do not trigger merge-conflict storms, CI queue congestion, or API throttling. Otherwise, it scans rows in top-to-bottom priority order for the first eligible candidate:
   * The `Owner` column in the backlog table is empty.
   * All issue numbers listed in the `Prerequisite` column are closed (or `None`).
   * Fetching the individual issue confirms it is `OPEN`, has no assignees, and has none of the blocking labels (`needs-triage`, `needs-clarification`, `needs-human`, `blocked`).
   * Two-step claim protocol: The runner assigns itself to the individual issue (`gh issue edit <n> --add-assignee @me`), pauses for a short randomized jitter, and verifies sole ownership from the assignment timeline (unassigning itself and moving to the next row if another agent's assignment timestamp precedes its own). Once sole ownership is verified, it acquires `refs/fabrica/locks/backlog`, records `@<agent>` in the Backlog Issue `Owner` column, verifies the edit, releases the lock, and enters Stage 2.

If none of the three tiers yields work, the runner sleeps for `polling.interval_seconds` (adjusted upward when rate-limit backoff applies) and repeats Stage 1.

#### Stage 2: Assess readiness

Readiness runs before creating a feature worktree so issues bounced back to humans leave no orphaned branches or worktrees behind. The runner updates a clean local checkout of `origin/<default>`, loads the issue body, comment history, and linked context, and launches a fresh Copilot CLI session with the `readiness` model.

The session evaluates whether the issue specification is clear, complete, not already satisfied on `origin/<default>`, and appropriately scoped for a single reviewable PR against the current codebase and active ADRs:

* `already_resolved`: If `origin/<default>` already satisfies every acceptance criterion, the runner does not unilaterally close the issue; instead it posts structured evidence citing the commits, file paths, and symbols verifying each criterion, applies `needs-human` for human close confirmation, removes the agent's assignee, assigns the resolved human owner, clears the `Owner` cell and notes `Appears already resolved` in the Backlog Issue under lock, and returns to Stage 1.
* `too_complex`: If the issue spans too many independent subsystems or deliverables to produce a small, cleanly reviewable PR in a single story, the runner posts the complexity rationale along with a high-level suggested split, applies `needs-clarification`, removes the agent's assignee, assigns the resolved human owner, clears the `Owner` cell and notes `Too complex; needs decomposition` in the Backlog Issue under lock, and returns to Stage 1. (Automated multi-issue decomposition drafting is deferred to follow-up Issue `#18`.)
* `needs_clarification`: If specifications are ambiguous or incomplete, the runner posts a structured comment on the issue detailing the specific ambiguities, relevant file references, and concrete questions to answer. It adds the `needs-clarification` label, removes the agent's assignee, assigns the resolved human owner (the issue creator, or the timeline fallback if agent-authored), clears the `Owner` cell and notes `Needs clarification` in the Backlog Issue under lock, and returns to Stage 1. When a human later answers and clears `needs-clarification` (and unassigns themselves), the issue becomes eligible again on the next poll.
* `ready`: If the issue is clear, unresolved, and well-scoped for a single reviewable PR, the runner proceeds to Stage 3 subject to [workflow push preflight](./0039-workflow-push-preflight.md).

#### Stage 3: Implement and open PR

The runner creates an isolated local Git worktree and branch from `origin/<default>` (using the naming convention `issue/<n>-<slug>`). It launches a fresh Copilot CLI session inside that worktree using the `implementation` model, passing the issue specification, comments, and repository instructions (`AGENTS.md` and applicable ADRs).

The implementation session builds the change end to end, writes or updates focused tests, runs local validation commands, and commits its changes on the feature branch. Once the session exits cleanly and passes Git post-condition checks, the outer runner enforces a **deterministic local verification gate** before pushing:

* If `checks.local_command` is configured (for example `./tools/check`), the runner executes it directly in the feature worktree (bounded by `checks.local_timeout_seconds`) rather than trusting advisory LLM-reported test output.
* If `checks.local_command` fails due to a transient host/runtime crash (OS signal termination, POSIX shell signal exit code `129..=192`, or runtime/worker crash signatures such as `SIGBUS`, `SIGSEGV`, `SIGABRT`, `SIGILL`, `Bus error`, `Segmentation fault`, or worker fork signal termination in the output tail), the runner retries `checks.local_command` deterministically up to `limits.max_local_flake_retries` (default `1`, `0` disables) per `HEAD` SHA without invoking `ci_fix` or consuming `local_fix_attempts`, emitting `retry.checked` (`counter: "local_flake_retries"`).
* If `checks.local_command` fails with a non-crash error (or after `limits.max_local_flake_retries` is exhausted for the current `HEAD` SHA), the runner loops locally inside the worktree up to `limits.max_local_fix_attempts`: it invokes a fresh `ci_fix` Copilot CLI session with the failing command and output (with `pr_number: null` because no PR exists yet). On `status: "fixed"`, the runner verifies new commits and a clean working tree; on `status: "transient_flake"`, the runner verifies HEAD is unchanged (`commits_ahead_of_base == 0`) with a clean working tree (consuming that `local_fix_attempts` slot). In both cases the runner independently re-runs `checks.local_command`.
* If the local gate still fails after `limits.max_local_fix_attempts`, or if the implementation session produces no commits or fails fatally, the runner executes Human Escalation and cleans up without pushing a broken branch or opening a failing PR.

Once the local verification gate passes (or when `checks.local_command` is `null`), the runner pushes the branch with the agent's `GH_TOKEN`, creates a pull request targeting the resolved default branch via `gh pr create` with `Closes #<n>` and a runner-verified validation summary in the body, applies the `needs-review` label, and updates the Backlog Issue `Outcome` under lock (for example, `PR #<pr> awaiting checks/review`) while retaining issue assignment and backlog ownership. With `review.wait_for_ci: true`, peers wait until CI checks pass on `headRefOid` before claiming the PR in Stage 1 Tier 2.

Instead of blocking idle while waiting for CI or peer review, the authoring agent returns immediately to Stage 1 so it can review peers' green PRs in Tier 2 while its own PR progresses.

#### Stage 4: Peer code review

A peer agent (`pr.author != @me`) that claimed the PR in Stage 1 Tier 2 executes Stage 4 using its own `GH_TOKEN`. Because the reviewer is an independent process and distinct GitHub identity from the author, two invariants hold automatically without sharing credentials:

* The review session runs against an isolated clean checkout (or worktree) of the PR head SHA with only the issue specification, codebase, ADRs, trusted `origin/<default>` instruction guides (per [ADR 0003](./0003-stage-prompts-contracts-observability.md)), prior PR review threads (within configured prompt budgets so re-reviews verify prior fixes and check for regressions without repeating or contradicting earlier rounds), and PR diff, eliminating author-session confirmation bias.
* GitHub accepts formal `APPROVE` and `REQUEST_CHANGES` reviews under strict branch protection rules, including *"Require approval of the most recent reviewable push"*, because the reviewer neither authored the PR nor pushed its commits.

The peer runner launches a fresh Copilot CLI session using the `review` model (with a strict high-signal bar treating zero findings as ideal on clean PRs) and submits its structured `commit_id`-pinned review on the PR via the GitHub Reviews API (approving when no blocking issues remain, or requesting changes with concrete file and line feedback). On `APPROVE`, any remaining `non_blocking` findings are folded into an informational `## Non-blocking notes` section in the top-level review body rather than posted as unresolved inline review threads. Before returning to Stage 1, the peer removes its temporary worktree, releases its claim and updates `needs-review` as follows:

* On `REQUEST_CHANGES`: remove `needs-review` immediately so the authoring agent resumes Stage 5a.
* On `APPROVE`: count distinct non-author peer approvals on the current `headRefOid`. Keep `needs-review` while below quorum or while an automated blocker remains. For substitution, delay claim release through [targeted dismissal and reconciliation](./0027-trusted-peer-re-review.md). Require fresh quorum and no blockers before clearing the label. An approval alone cannot override a change request.

#### Stage 5: PR convergence loop

The authoring agent resumes its PR from Stage 1 Tier 1 once `needs-review` is cleared (or when CI fails). Pull request finalization is modeled as a bounded convergence loop rather than a single linear pass because fixing review feedback, fixing CI failures, and merging the default branch all push new commits that invalidate prior CI results and may dismiss prior approvals. Whenever Stages 5a, 5b, or 5c create new commits locally, the outer runner runs `checks.local_command` (when configured, bounded by `limits.max_local_fix_attempts`) before pushing so local regressions never waste CI minutes or peer review tokens.

Because the author returns to Stage 1 between peer review rounds and any agent may restart mid-flight, retry budgets are derived from GitHub state rather than held solely in runner memory:

* `review_rounds`: derived from both `CHANGES_REQUESTED` reviews submitted on the PR and author-posted Stage 5a `feedback` attempt marker comments (`<!-- fabrica:attempt v=1 type=feedback count=<n> head=<sha> ... -->`) after any `needs-human` reset (`max(changes_requested_count, feedback_attempts + 1)`), so repeated feedback cycles on `APPROVED` or `COMMENTED` PRs cannot bypass `limits.max_review_rounds`.
* `ci_fix_attempts` and `sync_attempts`: derived from lightweight structured marker comments posted by the runner on the PR when executing a fix or sync cycle (for example, `<!-- fabrica:attempt v=1 type=ci_fix count=1 head=<sha> -->`).

Each counter is checked against `limits` in `.fabrica/config.yml` before invoking the corresponding sub-phase:

* Sub-phase 5a (Assess and address feedback): The runner fetches all unresolved PR review comments and reviews, including Stage 4 peer reviews and any human or GitHub Copilot Code Review comments, excluding unresolved threads whose latest comment is already from the PR author so already-answered threads never trigger re-entry loops. Before invoking feedback, the runner enforces `limits.max_review_rounds` unconditionally across both `CHANGES_REQUESTED` reviews and prior Stage 5a `feedback` cycles (even when `REQUEST_CHANGES` is not active) and escalates to `needs-human` if exceeded. When actionable unresolved feedback or `REQUEST_CHANGES` exists, a fresh Copilot CLI session (`feedback` model) evaluates every item in the author's worktree: prioritizing `blocking` findings and direct human requests, implementing justified changes, or preferring `deferred` (for Stage 7 follow-up discovery) or `declined` with concrete rationale over churning commits for optional non-blocking nits—especially on already-approved PRs. After any new commits pass `checks.local_command`, the runner pushes the branch, posts itemized replies on the PR, resolves addressed inline review threads, and records a `type=feedback` attempt marker comment. If `REQUEST_CHANGES` is active or branch protection requires re-approval after new pushes, the runner applies `needs-review` and returns to Stage 1 so independent peers perform the next Stage 4 review once CI is green.
* Sub-phase 5b (Attribute, watch, and fix CI): The runner monitors GitHub Actions checks on the current PR head SHA until all required checks reach a terminal state (bounded by `polling.ci_timeout_seconds`). When any check fails, the outer runner deterministically classifies the failure before invoking `ci_fix` by checking the latest default-branch workflow status for matching check names and inspecting runner/job conclusions:
  * `pr_regression`: The check passes on the default branch (or the failure is attributable to PR changes). The runner checks `ci_fix_attempts` against `limits.max_ci_fix_attempts` (default `2`), downloads failing job logs (`gh run view --log-failed`), and invokes a fresh Copilot CLI session (`ci_fix` model) to diagnose and repair the failure. On `status: "fixed"`, the runner runs `checks.local_command` locally, pushes the fix, records the attempt marker comment, and re-enters Stage 5b (or applies `needs-review` and returns to Stage 1 if branch protection dismissed prior approvals or peer review is still pending). On `status: "transient_flake"` (unchanged HEAD, clean working tree), the runner does not push or post a `type=ci_fix` attempt marker and instead routes through the bounded `limits.max_ci_infra_reruns` + `gh run rerun --failed` path (escalating cleanly with `max_ci_infra_reruns_exceeded` or `ci_infra_rerun_unavailable` if reruns cannot proceed).
  * `inherited_from_main`: The same check is currently failing on the resolved default branch. The runner does **not** invoke `ci_fix` (preventing agents from wasting tokens or weakening tests to mask an upstream break); it posts a diagnostic status comment and pauses or escalates cleanly to `needs-human` without consuming `ci_fix_attempts` if the default branch remains red beyond the wait window.
  * `infra_flake`: The failure reflects GitHub Actions infrastructure or runner instability (such as `startup_failure`, lost runner, or transient platform error). The runner triggers `gh run rerun --failed` up to `limits.max_ci_infra_reruns` (default `2`) without invoking `ci_fix` or consuming `ci_fix_attempts`, escalating to `needs-human` if flakes persist.
  * `unknown`: Attribution cannot confirm whether the failure is PR-local or inherited (for example, no recent default-branch check baseline exists or logs are inconclusive). The runner **never** auto-merges on `unknown` and escalates cleanly to `needs-human` with the failing check details.
* Sub-phase 5c (Check mergeability and sync only when needed): Once CI passes and `review.required_approvals` reviews are satisfied, the runner uses GitHub's mergeability for the current head SHA. When `mergeable` is `true` and `mergeable_state` is not `dirty`, `behind`, `conflicting`, or `unknown`, the runner proceeds to Stage 6 without spending a `sync_attempts` retry, even if `origin/<default>` advanced. An unrelated base commit alone should not invalidate a reviewed head or restart CI. The Stage 6a human gate still applies.
  * Sync when `mergeable` is `false` or GitHub reports `dirty`, `behind` (including strict up-to-date branch rules), or `conflicting`. When `origin/<default>` is not an ancestor of the head, a Stage 6b `BaseConflictOrOutOfDate` rejection also forces a sync for that head SHA.
  * Otherwise, if `mergeable` is absent or `mergeable_state` is `unknown`, poll up to `MAX_MERGEABILITY_RETRIES`. Restart convergence if the head changes. If mergeability remains unknown, sync only when `origin/<default>` is not an ancestor of the head.
  * For a required sync, check `limits.max_sync_attempts`, fetch and merge `origin/<default>`, invoke `conflict_resolution` only for conflicts, and run `checks.local_command` locally. After pushing and posting the sync summary and attempt marker, return to Stage 5b to verify the new head and re-apply `needs-review` if approvals were dismissed.

If any retry counter or CI timeout is exceeded, the runner executes the **Human Escalation** path: it posts a diagnostic summary on the PR and issue explaining what failed and what was attempted, removes `needs-review` if present, applies the `needs-human` label, removes its own issue assignee, assigns the resolved human owner (the issue creator, or the timeline fallback if agent-authored), clears the `Owner` cell in the Backlog Issue under lock (noting `Needs human`), removes the local worktree, and returns to Stage 1.

For paired escalations and automation-eligible human merge handoffs, record both label applications under [ADR 0030](./0030-paired-hold-release.md). Before a linked issue hold blocks Tier 1c, the foreground author reconciles an authorized PR release against that receipt. A matching release lifts only the issue hold; independent holds and all merge gates remain in force.

#### Stage 6: Merge and backlog update

When the PR has `review.required_approvals` distinct non-author approvals on the latest head SHA, all required checks pass (with zero `unknown` or unresolved CI failures), and the branch is cleanly mergeable against the default branch, the runner first evaluates the **human reserved-path merge gate**:

* Inspect the PR's changed file paths against `merge.require_human_paths` (glob patterns, defaulting to `.fabrica/**` and `.github/workflows/**` so agents can never self-modify factory configuration, prompt overrides, or CI workflows without human sign-off) and check whether either the PR or linked issue carries the optional `require-human-merge` label.
* If any changed path matches `merge.require_human_paths` or `require-human-merge` is present, check whether an **authorized human `APPROVED` review pinned to the exact `headRefOid`** already satisfies the gate:
  * A review satisfies the gate **only** when the reviewer is not the PR author, is not a bot account (login does not end with `[bot]`), holds repository `write`, `maintain`, or `admin` permission (verified via the collaborator permission API rather than trusting `author_association` alone), and their **latest** decisive non-`COMMENTED` review on the PR (`APPROVED`, `CHANGES_REQUESTED`, or `DISMISSED`) is `APPROVED` with `commit_id == headRefOid`. Removing `needs-human` alone never bypasses the gate, and any subsequent push (for example, Stage 5 conflict resolution or feedback fixes) changes `headRefOid` and re-engages the gate until re-approved on the new commit.
  * When a valid authorized human approval matches `headRefOid` and the PR does not modify `.github/workflows/**`, the runner proceeds directly to Stage 6b (`gh pr merge`, issue close confirmation, and `BacklogMutation::Complete`) and Stage 7 (follow-up discovery, telemetry, and worktree cleanup).
  * Because GitHub App tokens without `workflows: write` cannot merge PRs modifying `.github/workflows/**`, human-approved PRs touching `.github/workflows/**` (or returning GitHub's missing-`workflows`-permission 403 on merge) fall back cleanly to the manual-merge handoff (`needs-human`) with an explicit workflow-permissions note.
* Otherwise (no matching authorized human approval on `headRefOid`, or manual-merge fallback), the runner stops **before** `gh pr merge`: it posts a concise merge-readiness summary listing the matched reserved paths, verification results, and instructions to either approve the commit and remove `needs-human` for automated merge + Stage 7 cleanup or merge manually (noting `.github/workflows/**` requires manual merge), applies `needs-human` on both the PR and linked issue (preventing another agent from re-claiming the issue), removes `@me` from issue assignees, assigns the resolved human owner, updates the Backlog Issue under lock (clearing `Owner` and setting `Outcome` to `Ready for human merge: PR #<pr>`), removes the local worktree, and returns to Stage 1.

Otherwise, Stage 6b merges the PR via `gh pr merge` using the configured `merge.strategy` (deleting the remote feature branch when `merge.delete_branch` is true). On a recoverable HTTP `405`/`409`, the runner returns to Stage 5. For `BaseConflictOrOutOfDate`, it records the rejected SHA in `base_sync_required_heads` and reuses the worktree so Stage 5c syncs when `origin/<default>` is not an ancestor even if GitHub still reports a clean PR. If the base is already an ancestor and GitHub reports no conflict or required update, Stage 5 retries Stage 6b directly without entering Stage 5c or checking `sync_attempts`. A remote head change instead requires reconstructing the worktree. The per-SHA merge-race cap and `limits.max_sync_attempts` bound retries.

The runner verifies that the linked issue closed via `Closes #<n>` (closing it explicitly with `gh issue close` if needed). It then acquires `refs/fabrica/locks/backlog`, removes the completed issue's row from the Backlog Issue table, updates any remaining rows whose `Prerequisite` column referenced `#<n>` (stripping `#<n>` or replacing the last resolved prerequisite with `None`), verifies the write, and releases the lock.

#### Stage 7: Follow-up discovery and cleanup

After merging, the runner invokes a fresh read-only Copilot CLI session (`followup` model) over the closed issue, merged PR diff and review discussion. A clean merge should normally produce `proposals: []`. Stage 7 is not a second general review. A deferred note alone does not warrant a ticket.

Propose work only if the merged code or review shows a concrete trigger with material consequences for users, operations or correctness, or if evidence shows that an explicitly deferred, consequential commitment remains unmet. Cite the source and explain what would change. Apply the same test to convention changes and follow-ups of follow-ups. Omit hypothetical hardening, adjacent cleanup, stylistic or minor documentation polish and low-impact consistency work. Group symptoms, call sites and tests by root cause; keep independent problems separate. The [ADR 0003](./0003-stage-prompts-contracts-observability.md) limit of five is a safety bound, not a target.

For each warranted follow-up (constrained to genuine deliverables rather than trivial nits), the runner creates a new GitHub Issue referencing the completed issue and PR, applies the `needs-triage` label, and assigns the resolved human owner (the completed parent issue's creator, or the timeline fallback if agent-authored). Issue Agents never insert un-triaged issues directly into the prioritized Backlog Issue table; humans review triaged stories and place them in priority order.

Finally, the runner removes the local Git worktree (`git worktree remove --force`) and deletes the local feature branch (`git branch -D`), leaving the client workspace clean before returning to Stage 1.

### 5. Standard label taxonomy

The lifecycle relies on five lightweight repository labels to coordinate state between peer Issue Agents and humans:

| Label                 | Applied by                       | Meaning                                                                             |
|-----------------------|----------------------------------|-------------------------------------------------------------------------------------|
| `fabrica:backlog`     | Human / setup                    | Identifies the open central Backlog Issue when `backlog.issue` is unset             |
| `needs-review`        | Author agent (Stages 3, 5)       | Pull request awaits Stage 4 peer review; removed when required approvals are met    |
| `needs-clarification` | Agent (Stage 2)                  | Specification needs human answers or decomposition before any agent may re-claim it |
| `needs-human`         | Agent (Stages 2-6)               | Hit an error, retry cap, already-resolved check, or reserved-path merge gate        |
| `needs-triage`        | Issue template / Agent (Stage 7) | New or follow-up issue awaiting human triage; blocks agent claims until removed     |

Newly created issues default to `needs-triage` (through repository issue templates for human-filed issues and automatically in Stage 7 for agent-filed follow-ups). Because Stage 1 Tier 3 requires both membership in the central Backlog Issue and the absence of `needs-triage`, no work is executed until a human explicitly triages the issue, removes `needs-triage`, and places it in priority order.

Repositories may also apply an optional `require-human-merge` label to any issue or PR to force Stage 6 to stop at the human merge gate even when the PR does not touch a path in `merge.require_human_paths`.

## Alternatives considered

### Action-synced central Backlog Issue

Keeping worker agents strictly read-only on the central Backlog Issue and relying on a GitHub Actions synchronization workflow avoids lock management entirely. We rejected this option because maintaining a separate sync workflow adds deployment complexity for adopting repositories and introduces eventual-consistency delays between claiming or closing an issue and the backlog table reflecting ownership and unblocked prerequisites. Direct edits guarded by an atomic `refs/fabrica/locks/backlog` lease keep backlog state immediately consistent while preventing concurrent agent overwrites.

### Single long-lived Copilot CLI session for the entire lifecycle

Running all seven stages inside one continuous Copilot CLI session avoids building an outer state-machine runner. We rejected this option because a single session cannot cleanly separate authoring and reviewing identities, accumulates noisy context across polling and CI waits, makes per-stage model selection difficult, and cannot deterministically enforce hard retry limits or crash recovery.

### Inline Reviewer stage with a second token per runner

Running Stage 4 inline inside the authoring runner using a separate `FABRICA_REVIEWER_TOKEN` avoids asynchronous handoffs between agents. We rejected this option because it requires provisioning two repository credentials inside every worker process, weakens least-privilege identity isolation, and prevents agents from pipelining reviews across a pool of distinct identities. Pull-based peer review lets each agent hold only its own single `GH_TOKEN` while producing a natural multi-actor audit trail on GitHub.

### Full ownership baton-pass to the reviewer at Stage 4

Transferring full ownership of Stages 4 through 7 to a peer reviewer after Stage 3 frees the original author to claim a new backlog issue immediately. We rejected this option because having the reviewer both request changes and push fix commits in Stage 5 weakens separation of duties and fails under GitHub branch protection rules such as *"Require approval of the most recent reviewable push"*. Keeping Stages 5 through 7 with the authoring agent while peers execute Stage 4 mirrors human engineering workflows and avoids self-review lockouts.

### Random upfront reviewer assignment instead of pull-based claiming

Having the author assign a specific peer agent at random when opening a PR simplifies review routing. We rejected this option because a randomly selected peer may be offline, crashed, or occupied with a long implementation task while other peers sit idle. Pull-based Tier 2 claiming distributes reviews automatically across whichever non-author peers are online and available.

### Static human roster in `.fabrica/config.yml`

Maintaining explicit `humans.clarification` and `humans.triage` lists in `.fabrica/config.yml` gives repositories explicit rotation control over who receives escalations. We rejected this option to avoid stale roster maintenance and to route questions directly to the person with the most context: the issue creator (with timeline-based fallback to the human triager or Backlog Issue creator when an issue was filed by an agent). Explicit human rosters can be added later if teams need dedicated triage rotations.

### Creating the Git worktree in Stage 1 before readiness assessment

Creating a feature branch and worktree immediately upon claiming an issue matches the simplest mental model. We moved worktree creation to Stage 3 so issues that fail readiness in Stage 2 do not incur unnecessary Git worktree setup and teardown, keeping Stage 2 read-only against a clean `origin/<default>` checkout.

### Linear Stage 7 merge immediately after resolving default-branch conflicts

Merging directly after resolving conflicts against the default branch avoids an extra CI cycle. We rejected this option because conflict resolution produces a new commit that has never been tested by CI and may break builds or tests silently. Routing default-branch merges back into Stage 5b guarantees every merged commit passes CI on its exact head SHA.

## Consequences

### Positive

* Each agent process holds only a single per-agent `GH_TOKEN` identity, enforcing least-privilege credentials and realistic multi-actor GitHub collaboration across a homogeneous agent pool.
* Three-tier work selection prioritizes finishing owned work and unblocking peer reviews ahead of claiming new issues, preventing pool-wide review deadlocks without requiring dedicated reviewer-only bots.
* Deterministic pre-push local verification (`checks.local_command`), CI-before-review gating (`review.wait_for_ci`), and CI failure attribution shift cheap feedback left, avoid wasting review tokens on broken PRs, and stop `ci_fix` from masking inherited default-branch breaks or runner flakes.
* Keeping Stages 5 through 7 with the authoring agent while independent cross-model peers execute Stage 4 (`review.required_approvals`) satisfies strict GitHub branch protection rules, including *"Require approval of the most recent reviewable push"*, and eliminates author-session confirmation bias.
* The human reserved-path merge gate (`merge.require_human_paths` and `require-human-merge`) prevents autonomous agents from self-modifying factory configuration, prompts, CI workflows, or other high-risk paths without explicit human merge sign-off.
* Repo-wide CONWIP limits (`limits.max_active_backlog_items`) and conditional/rate-limit-aware polling keep multi-agent pools from triggering merge-conflict storms, CI congestion, or GitHub API throttling.
* Concurrent Issue Agents can claim work, update ownership, and unblock dependent backlog items immediately without needing a separate backlog synchronization GitHub Action.
* Fresh per-stage Copilot CLI sessions and GitHub-backed retry counters prevent context drift, support specialized models per stage, and recover cleanly across agent restarts or host switches.
* Bounded convergence loops, expanded Stage 2 readiness verdicts (`already_resolved`, `too_complex`), and explicit human escalation (`needs-clarification`, `needs-human`, `needs-triage`) prevent infinite token loops while keeping humans in control of ambiguity, scope, and prioritization.

### Trade-offs and follow-up work

* Adopting repositories must run at least `review.required_approvals + 1` Issue Agent instances with distinct `GH_TOKEN` identities (at least two by default, or three when `required_approvals: 2`, unless human reviewers participate) so every PR can be reviewed and approved by distinct non-author peers, and grant `contents: write` to allow PR branch pushes, merges, and atomic `refs/fabrica/locks/backlog` lease creation.
* Asynchronous peer review and `review.wait_for_ci: true` introduce pickup latency between PR creation (or feedback fixes), CI completion, and peer review execution, trading raw speed for lower wasted review spend and fewer stale-head races.
* Simultaneous human edits to the central Backlog Issue in the GitHub web UI do not acquire the Git-ref lock; while post-write verification catches and retries overwritten edits, heavy concurrent human restructuring of the table during active agent runs may still require occasional retries.
* When Stage 6 stops at the human reserved-path merge gate and a human merges manually (required for `.github/workflows/**` changes when the agent lacks `workflows: write`), a human must finalize or close the corresponding Backlog Issue row if no automated post-merge reconciliation is running yet; for other gated PRs, approving the head commit and removing `needs-human` returns the PR to automated Stage 6b merge, Backlog completion, and Stage 7 cleanup.
* The deterministic outer runner itself must be implemented in a chosen runtime stack, and the Backlog Issue markdown table parser/formatter and structured attempt marker comments must follow strict, documented schemas.

## Follow-up decisions

Subsequent ADRs will specify:

* Outer runner implementation language, packaging, and downstream repository adoption model (established in [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md))
* Exact Backlog Issue markdown schema, parser tolerance rules, and lock-lease edge-case handling (established in [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md))
* Prompt templates, structured output contracts between the outer runner and each Copilot CLI stage, and observability/logging formats (established in [ADR 0003](./0003-stage-prompts-contracts-observability.md))
* Deterministic test-validity verification for bug fixes and new tests (tracked in Issue #17)
* Automated issue decomposition stage for oversized backlog items bounced by Stage 2 (tracked in Issue #18)
* Software factory telemetry database, central state ledger, and outbox-first GitHub writes (tracked in Issue #19)
* Optional pre-implementation design critique phase and multi-model decision council (tracked in Issue #20)
* Pluggable verification gates and multimodal UI/visual review support (tracked in Issue #21)
* Post-merge outcome verification, production telemetry ingestion, and soak evaluation (tracked in Issue #22)
