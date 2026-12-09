---
title: "ADR 0002: Issue Agent Core Lifecycle"
description: Defines the seven-stage state machine, outer runner architecture, peer-pool code review, three-tier work selection, concurrency-safe backlog edits, and repository configuration for the Fabrica Issue Agent
author: Tim Park
ms.date: 2026-12-09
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
estimated_reading_time: 12
---

## Decision summary

* Status: Accepted (2026-12-09)
* Subsystems: `agent`, `backlog`, `config`
* An Issue Agent operates as a deterministic outer state-machine runner using a single per-agent `GH_TOKEN` identity. It owns polling, work claiming, Git worktrees, `gh` CLI mutations, and GitHub-backed retry budgets, while invoking fresh, stage-scoped GitHub Copilot CLI (`copilot`) sessions for each reasoning stage.
* The lifecycle follows seven stages: Identify and Claim Work, Assess Readiness, Implement and Open PR, Peer Code Review, PR Convergence Loop (feedback, CI, and `main` sync), Merge and Backlog Update, and Follow-up Discovery and Cleanup.
* Stage 1 uses a three-tier priority order to select work: (1) resume or advance actionable owned work, (2) claim an open peer PR awaiting review (`needs-review` where `author != @me`), and (3) claim the next eligible issue from the central Backlog Issue.
* Stage 4 (Peer Code Review) is executed asynchronously by an independent peer agent from the agent pool using its own `GH_TOKEN`, while the authoring agent retains ownership of the issue and PR across Stages 5 through 7, mirroring human engineering workflows and staying compatible with strict branch protection rules.
* Issue Agents update the central Backlog Issue directly when claiming, releasing, or closing work, protected by an atomic short-TTL Git-ref lock (`refs/fabrica/locks/backlog`), surgical row patching, and post-write verification.
* Retry counters (`review_rounds`, `ci_fix_attempts`, `sync_attempts`) are derived from GitHub PR state rather than runner memory so retry limits remain enforced across restarts and peer review round-trips.
* Target repository metadata, Backlog Issue discovery, per-stage models, polling intervals, and retry caps live in a repository-tracked `.fabrica/config.yml` file with local CLI flag and environment variable overrides. Clarifications, escalations, and follow-up triage issues route back to the issue creator (with a timeline fallback when an issue was filed by an agent) rather than a static human roster.

## Context

[ADR 0001](./0001-monorepo-structure.md) established the minimal Fabrica monorepo, GitHub Issues backlog concept, decoupled `gh` CLI identity model, and lean devcontainer. To turn that foundation into a working software factory, we need an explicit operational contract for the primary autonomous worker: the Issue Agent.

An Issue Agent must operate unattended across long-running loops, potentially alongside other concurrent Issue Agents and human contributors. Four operational risks drive this design:

* Claim and backlog races when multiple agents poll the same prioritized queue concurrently
* Context drift, confirmation bias, and GitHub self-approval blocks if one continuous agent session both authors and reviews its own pull request
* Non-linear pull request convergence, because addressing review comments, fixing CI failures, or merging `main` creates new commits that invalidate prior CI checks and potentially stale review approvals
* Infinite retry loops on flaky checks, broken `main`, or underspecified issues without explicit readiness gates, retry budgets, and human escalation paths

## Decisions

### 1. Deterministic outer runner with stage-scoped Copilot CLI sessions

The Issue Agent splits responsibilities cleanly between deterministic orchestration and language-model reasoning:

* The outer runner (a deterministic state machine) executes three-tier polling, startup resume checks, claim verification, lock acquisition, Git worktree creation and cleanup, `gh` CLI queries and mutations, and GitHub-backed retry tracking under the agent's own `GH_TOKEN`.
* Each reasoning step invokes a fresh, non-interactive GitHub Copilot CLI (`copilot`) session scoped to that stage's prompt, repository view, and configured model.

Running fresh sessions per stage eliminates cross-stage context rot, lets repositories assign specialized models per stage (for example, a reasoning-heavy model for readiness assessment or code review and a coding-focused model for implementation), keeps retry ceilings strictly enforced outside the model, and allows crash recovery from GitHub state alone.

### 2. Discovery and configuration via `.fabrica/config.yml` with local overrides

Adopting repositories declare shared factory settings in a repository-tracked `.fabrica/config.yml` file on `main`. Agent instances load this file at startup (and refresh it from `origin/main` before each new work item) and apply local environment variable or CLI flag overrides for runtime-specific settings such as target repository, agent token, worktree location, or model overrides.

```yaml
# .fabrica/config.yml
version: 1

repo: owner/name # Optional; defaults to local git origin / gh repo view

backlog:
  label: fabrica:backlog # Used to locate the open central Backlog Issue
  issue: null           # Optional explicit issue number; overrides label lookup

models:
  default: gemini-4-neon
  readiness: null           # Inherits default when null
  implementation: null
  review: claude-opus-5.5    # Overrides default for code review
  feedback: null
  ci_fix: null
  conflict_resolution: null
  followup: null

polling:
  interval_seconds: 60
  ci_poll_interval_seconds: 30
  ci_timeout_seconds: 1800
  review_claim_timeout_seconds: 900

limits:
  max_active_issues_per_agent: 1
  max_review_rounds: 3
  max_ci_fix_attempts: 3
  max_sync_attempts: 3

locks:
  backlog_ttl_seconds: 60
  max_acquire_attempts: 5

merge:
  strategy: squash # squash | merge | rebase
  delete_branch: true
```

Discovery rules resolve in strict precedence order (CLI flags, then environment variables, then `.fabrica/config.yml`, then built-in defaults):

* Target repository: resolved from `--repo` or `FABRICA_REPO`, then `.fabrica/config.yml` `repo`, then the local clone's `origin` remote via `gh repo view --json nameWithOwner`.
* Central Backlog Issue: resolved from `backlog.issue` when set; otherwise discovered with `gh issue list --label <backlog.label> --state open --json number`. If zero or multiple open issues match when no explicit number is configured, the runner logs a fatal configuration error rather than guessing.
* Human routing: clarifications (Stage 2), escalations (Stage 5), and follow-up triage issues (Stage 7) are assigned to the issue creator (`issue.author`, or the completed parent issue's creator for Stage 7 follow-ups) rather than a static list in `.fabrica/config.yml`. If that creator is an agent or bot account (for example, a previously triaged Stage 7 follow-up), the runner inspects the issue timeline and assigns the human who removed `needs-triage`, falling back to the central Backlog Issue's creator and finally leaving the issue unassigned under its `needs-*` label if no human account is found.
* Decoupled peer identities: Copilot CLI credentials remain separate from repository actor credentials per [ADR 0001](./0001-monorepo-structure.md). Each Issue Agent instance runs with a single per-agent `GH_TOKEN` (for example, a pool of distinct identities such as `adam`, `betty`, `charlie`, `dale`, and `edith`). No runner holds another agent's token, and no tokens are stored in `.fabrica/config.yml`.
* Per-stage models: resolved from stage-specific environment overrides (`FABRICA_MODEL_<STAGE>`), then `FABRICA_MODEL`, then `models.<stage>`, then `models.default`.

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

1. Acquire a short-TTL lease ref at `refs/fabrica/locks/backlog` using `gh api` (`POST /repos/{owner}/{repo}/git/refs`) pointing to a lightweight commit (reusing `main`'s tree so no files change) whose message records the agent identity and UTC expiry timestamp (`backlog_ttl_seconds`). GitHub rejects concurrent creation atomically with HTTP `422`.
2. If the lock exists, inspect the lock commit's expiry. While unexpired, back off with randomized jitter up to `locks.max_acquire_attempts`. If expired (indicating a crashed holder), delete the stale ref and retry acquisition.
3. While holding the lock, fetch the latest Backlog Issue body, apply a surgical transformation touching only the target row (and dependent `Prerequisite` cells on completion) while preserving row order and all unrelated text verbatim, and submit `gh issue edit <backlog> --body`.
4. Re-read the Backlog Issue to confirm the intended mutation persisted (handling the rare case of a simultaneous human UI edit by re-applying once if overwritten), then delete `refs/fabrica/locks/backlog` only if it still points to the agent's own lock commit SHA.

### 4. Seven-stage Issue Agent lifecycle

Each agent in the pool runs a continuous state machine driven by three-tier work selection in Stage 1, peer-claimed code review in Stage 4, and GitHub-backed retry limits with deterministic cleanup on every exit path:

```text
                       +-----------------------------------+
                       | 1. Identify & Claim Work          |<----------------------+
                       |  Tier 1: Actionable owned work    |                       |
                       |  Tier 2: Peer PR (needs-review)   |                       |
                       |  Tier 3: Next backlog issue       |                       |
                       +---+-------------+-------------+---+                       |
                           |             |             |                           |
      Tier 2: peer PR      |   no work   |             | Tier 3: new issue         |
      (author != @me)      |   -> sleep  |             v                           |
            |              |   & retry   |   +---------+-------------+             |
            v              |             |   | 2. Assess Readiness   +--> needs    |
   +--------+------------+ |             |   | (clean main + thread) |    clarif. -+
   | 4. Peer Code Review | |             |   +---------+-------------+             |
   | (fresh checkout +   | |             |             | ready                     |
   |  peer GH_TOKEN;     | |             |             v                           |
   |  post review, clear | |             |   +---------+-------------+             |
   |  needs-review &     | |             |   | 3. Implement & Open PR|             |
   |  PR assignee)       | |             |   | (worktree, push, open |             |
   +--------+------------+ |             |   |  PR + needs-review)   +-------------+
            |              |             |   +-----------------------+  (author free
            +--------------|-------------|----------------------------+  for Tier 2)
                           |             |                                         |
            Tier 1: author |             | (Tier 1 also resumes                    |
            PR actionable  |             |  own Stage 2/3/4/5)                     |
            (needs-review  |             |                                         |
             cleared or    |             v                                         |
             CI failed)    |   +---------+-----------------+  retry budget         |
                           +-->| 5. PR Convergence Loop    |  exceeded             |
                               |  5a. Assess & Fix Feedback+--> needs-human,       |
                               |      (push + needs-review |    unassign, clear    |
                               |       -> Stage 1)         |    backlog, cleanup --+
                               |  5b. Watch & Fix CI       |                       |
                               |  5c. Sync main & Re-check |                       |
                               +-------------+-------------+                       |
                                             | approved + CI green + up to date    |
                                             v                                     |
                               +-------------+-------------+                       |
                               | 6. Merge & Backlog Update |                       |
                               | (merge PR, close issue,   |                       |
                               |  update backlog & deps)   |                       |
                               +-------------+-------------+                       |
                                             |                                     |
                                             v                                     |
                               +-------------+-------------+                       |
                               | 7. Follow-up & Cleanup    |                       |
                               | (file triage issues,      |                       |
                               |  remove worktree & branch)+-----------------------+
                               +---------------------------+
```

#### Stage 1: Identify and claim work

Every poll cycle evaluates work in a strict three-tier priority order so active work finishes before new work begins and peer reviews stay responsive without deadlocking the pool:

1. Tier 1 (Resume or advance actionable owned work): The runner inspects GitHub state for work already assigned to `@me` (excluding items labeled `needs-clarification` or `needs-human`):
   * Interrupted peer review: An open PR labeled `needs-review` where `author != @me` and `@me` is assigned on the PR resumes Stage 4 immediately.
   * Owned issue without an open PR: An open issue assigned to `@me` with no linked open PR resumes Stage 2 or Stage 3.
   * Actionable authored PR: An open issue assigned to `@me` whose linked PR is ready for author action resumes Stage 5 (or Stage 6 if already approved, green, and up to date). An authored PR is actionable when `needs-review` is absent (for example, a peer completed Stage 4 with `APPROVE` or `REQUEST_CHANGES`), or when CI checks have failed on the current head SHA. When the authored PR is simply awaiting peer review (`needs-review` is present and CI is not failing), Tier 1 skips it so the agent does not block idle and can service Tier 2 peer reviews.
   * Worktree reconstruction: If an owned PR or branch is resumed after a restart or on another host where no local worktree exists, the runner creates a fresh local worktree directly from the remote PR branch (`git fetch` and `git worktree add`).
2. Tier 2 (Claim an open peer PR for code review): If Tier 1 yields no actionable work, the runner queries open PRs carrying `needs-review` (excluding `needs-human`) where `author != @me` and either no PR assignee is set or an existing PR assignee's claim has exceeded `polling.review_claim_timeout_seconds` without a submitted review.
   * Ownership separation: Issue assignment remains with the author (matching the Backlog Issue `Owner` column), while PR assignment acts exclusively as the temporary Stage 4 review claim. This prevents Stage 1 resume collisions between author and reviewer.
   * Claim protocol: The candidate reviewer assigns itself to the PR (`gh pr edit <pr> --add-assignee @me`), pauses for a short randomized jitter, and verifies sole PR assignment via the PR's assignment timeline (unassigning itself and trying the next candidate if an earlier peer claimed first). If replacing a timed-out reviewer, the runner removes the stale assignee first. Upon confirming the claim, the runner enters Stage 4.
3. Tier 3 (Claim a new backlog issue): Only when Tier 1 and Tier 2 yield no work and the agent owns fewer than `limits.max_active_issues_per_agent` open issues, the runner fetches the central Backlog Issue and scans rows in top-to-bottom priority order for the first eligible candidate:
   * The `Owner` column in the backlog table is empty.
   * All issue numbers listed in the `Prerequisite` column are closed (or `None`).
   * Fetching the individual issue confirms it is `OPEN`, has no assignees, and has none of the blocking labels (`needs-triage`, `needs-clarification`, `needs-human`, `blocked`).
   * Two-step claim protocol: The runner assigns itself to the individual issue (`gh issue edit <n> --add-assignee @me`), pauses for a short randomized jitter, and verifies sole ownership from the assignment timeline (unassigning itself and moving to the next row if another agent's assignment timestamp precedes its own). Once sole ownership is verified, it acquires `refs/fabrica/locks/backlog`, records `@<agent>` in the Backlog Issue `Owner` column, verifies the edit, releases the lock, and enters Stage 2.

If none of the three tiers yields work, the runner sleeps for `polling.interval_seconds` and repeats Stage 1.

#### Stage 2: Assess readiness

Readiness runs before creating a feature worktree so issues bounced back to humans leave no orphaned branches or worktrees behind. The runner updates a clean local checkout of `origin/main`, loads the issue body, comment history, and linked context, and launches a fresh Copilot CLI session with the `readiness` model.

The session evaluates whether the issue specification is clear, complete, and actionable against the current codebase and active ADRs:

* If clarifications are required, the runner posts a structured comment on the issue detailing the specific ambiguities, relevant file references, and concrete questions to answer. It adds the `needs-clarification` label, removes the agent's assignee, assigns the resolved human owner (the issue creator, or the timeline fallback if agent-authored), clears the `Owner` cell and notes `Needs clarification` in the Backlog Issue under lock, and returns to Stage 1. When a human later answers and clears `needs-clarification` (and unassigns themselves), the issue becomes eligible again on the next poll.
* If no clarifications are needed, the runner proceeds to Stage 3.

#### Stage 3: Implement and open PR

The runner creates an isolated local Git worktree and branch from `origin/main` (using the naming convention `issue/<n>-<slug>`). It launches a fresh Copilot CLI session inside that worktree using the `implementation` model, passing the issue specification, comments, and repository instructions (`AGENTS.md` and applicable ADRs).

The implementation session builds the change end to end, writes or updates focused tests, runs local validation commands, and commits its changes on the feature branch. Once the session exits cleanly, the runner pushes the branch with the agent's `GH_TOKEN`, creates a pull request targeting `main` via `gh pr create` with `Closes #<n>` in the body, applies the `needs-review` label, and updates the Backlog Issue `Outcome` under lock (for example, `PR #<pr> awaiting review`) while retaining issue assignment and backlog ownership.

Instead of blocking idle while waiting for review, the authoring agent returns immediately to Stage 1 so it can review peers' PRs in Tier 2 while its own PR awaits a peer reviewer. If the implementation session produces no commits or fails fatally, the runner executes Human Escalation and cleans up.

#### Stage 4: Peer code review

A peer agent (`pr.author != @me`) that claimed the PR in Stage 1 Tier 2 executes Stage 4 using its own `GH_TOKEN`. Because the reviewer is an independent process and distinct GitHub identity from the author, two invariants hold automatically without sharing credentials:

* The review session runs against an isolated clean checkout (or worktree) of the PR head SHA with only the issue specification, codebase, ADRs, and PR diff (`gh pr diff`), eliminating author-session confirmation bias.
* GitHub accepts formal `APPROVE` and `REQUEST_CHANGES` reviews under strict branch protection rules, including *"Require approval of the most recent reviewable push"*, because the reviewer neither authored the PR nor pushed its commits.

The peer runner launches a fresh Copilot CLI session using the `review` model and posts its structured review on the PR via `gh pr review` (approving when no blocking issues remain, or requesting changes with concrete file and line feedback). Immediately after submitting the review, the peer removes the `needs-review` label, unassigns itself from the PR (`gh pr edit <pr> --remove-assignee @me`), removes its temporary review worktree, and returns to Stage 1.

#### Stage 5: PR convergence loop

The authoring agent resumes its PR from Stage 1 Tier 1 once `needs-review` is cleared (or when CI fails). Pull request finalization is modeled as a bounded convergence loop rather than a single linear pass because fixing review feedback, fixing CI failures, and merging `main` all push new commits that invalidate prior CI results and may dismiss prior approvals.

Because the author returns to Stage 1 between peer review rounds and any agent may restart mid-flight, retry budgets are derived from GitHub state rather than held solely in runner memory:

* `review_rounds`: counted from `CHANGES_REQUESTED` reviews submitted on the PR.
* `ci_fix_attempts` and `sync_attempts`: derived from lightweight structured marker comments posted by the runner on the PR when executing a fix or sync cycle (for example, `<!-- fabrica:attempt type=ci_fix count=1 head=<sha> -->`).

Each counter is checked against `limits` in `.fabrica/config.yml` before invoking the corresponding sub-phase:

* Sub-phase 5a (Assess and address feedback): The runner fetches all unresolved PR review comments and reviews, including Stage 4 peer reviews and any human or GitHub Copilot Code Review comments. When unresolved feedback exists, a fresh Copilot CLI session (`feedback` model) evaluates every item in the author's worktree: implementing justified changes or drafting a clear technical rationale when declining an item. The runner pushes any new commits and posts itemized replies on the PR. If `REQUEST_CHANGES` is active or branch protection requires re-approval after new pushes, the runner applies `needs-review` and returns to Stage 1 so an independent peer performs the next Stage 4 review.
* Sub-phase 5b (Watch and fix CI): The runner monitors GitHub Actions checks on the current PR head SHA until all required checks reach a terminal state (bounded by `polling.ci_timeout_seconds`). If any check fails, the runner checks `ci_fix_attempts`, downloads failing job logs (`gh run view --log-failed`), invokes a fresh Copilot CLI session (`ci_fix` model) to diagnose and repair the failure, pushes the fix, records the attempt marker comment, and re-enters Stage 5b (applying `needs-review` and returning to Stage 1 if branch protection dismissed prior approvals).
* Sub-phase 5c (Sync with `main` and check mergeability): Once CI passes and reviews are satisfied, the runner inspects PR mergeability (`gh pr view --json mergeStateStatus,mergeable,reviewDecision,headRefOid`). If the branch is behind `main` or has merge conflicts, the runner checks `sync_attempts`, fetches `origin/main`, merges `origin/main` into the worktree branch, and invokes a fresh Copilot CLI session (`conflict_resolution` model) if conflicts occur. After pushing and posting a PR comment summarizing the merge, conflict resolutions, and sync attempt marker, the runner loops back to Stage 5b (and re-applies `needs-review` if approvals were dismissed) so CI and review requirements verify the newly merged head commit before merging.

If any retry counter or CI timeout is exceeded, the runner executes the **Human Escalation** path: it posts a diagnostic summary on the PR and issue explaining what failed and what was attempted, removes `needs-review` if present, applies the `needs-human` label, removes its own issue assignee, assigns the resolved human owner (the issue creator, or the timeline fallback if agent-authored), clears the `Owner` cell in the Backlog Issue under lock (noting `Needs human`), removes the local worktree, and returns to Stage 1.

#### Stage 6: Merge and backlog update

When the PR is approved, all required checks pass on the latest head SHA, and the branch is cleanly mergeable against `main`, the runner merges the PR via `gh pr merge` using the configured `merge.strategy` (deleting the remote feature branch when `merge.delete_branch` is true).

The runner verifies that the linked issue closed via `Closes #<n>` (closing it explicitly with `gh issue close` if needed). It then acquires `refs/fabrica/locks/backlog`, removes the completed issue's row from the Backlog Issue table, updates any remaining rows whose `Prerequisite` column referenced `#<n>` (stripping `#<n>` or replacing the last resolved prerequisite with `None`), verifies the write, and releases the lock.

#### Stage 7: Follow-up discovery and cleanup

After merging, the runner invokes a fresh Copilot CLI session (`followup` model) over the closed issue, merged PR diff, review threads, and conflict notes to identify consequential deferred work, discovered edge cases, or follow-up stories that were intentionally scoped out.

For each warranted follow-up (constrained to genuine deliverables rather than trivial nits), the runner creates a new GitHub Issue referencing the completed issue and PR, applies the `needs-triage` label, and assigns the resolved human owner (the completed parent issue's creator, or the timeline fallback if agent-authored). Issue Agents never insert un-triaged issues directly into the prioritized Backlog Issue table; humans review triaged stories and place them in priority order.

Finally, the runner removes the local Git worktree (`git worktree remove --force`) and deletes the local feature branch (`git branch -D`), leaving the client workspace clean before returning to Stage 1.

### 5. Standard label taxonomy

The lifecycle relies on five lightweight repository labels to coordinate state between peer Issue Agents and humans:

| Label                 | Applied by                         | Meaning                                                                             |
|-----------------------|------------------------------------|-------------------------------------------------------------------------------------|
| `fabrica:backlog`     | Human / setup                      | Identifies the open central Backlog Issue when `backlog.issue` is unset             |
| `needs-review`        | Author agent (Stages 3, 5)         | Pull request awaits Stage 4 peer review; removed when a peer submits its review     |
| `needs-clarification` | Agent (Stage 2)                    | Specification requires human answers before any agent may re-claim it               |
| `needs-human`         | Agent (Stages 3-5)                 | Execution hit a fatal error or exhausted retry caps; awaits human action            |
| `needs-triage`        | Issue template / Agent (Stage 7)   | New or follow-up issue awaiting human triage; blocks agent claims until removed     |

Newly created issues default to `needs-triage` (through repository issue templates for human-filed issues and automatically in Stage 7 for agent-filed follow-ups). Because Stage 1 Tier 3 requires both membership in the central Backlog Issue and the absence of `needs-triage`, no work is executed until a human explicitly triages the issue, removes `needs-triage`, and places it in priority order.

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

Creating a feature branch and worktree immediately upon claiming an issue matches the simplest mental model. We moved worktree creation to Stage 3 so issues that fail readiness in Stage 2 do not incur unnecessary Git worktree setup and teardown, keeping Stage 2 read-only against a clean `origin/main` checkout.

### Linear Stage 7 merge immediately after resolving `main` conflicts

Merging directly after resolving conflicts against `main` avoids an extra CI cycle. We rejected this option because conflict resolution produces a new commit that has never been tested by CI and may break builds or tests silently. Routing `main` merges back into Stage 5b guarantees every merged commit passes CI on its exact head SHA.

## Consequences

### Positive

* Each agent process holds only a single per-agent `GH_TOKEN` identity, enforcing least-privilege credentials and realistic multi-actor GitHub collaboration across a homogeneous agent pool.
* Three-tier work selection prioritizes finishing owned work and unblocking peer reviews ahead of claiming new issues, preventing pool-wide review deadlocks without requiring dedicated reviewer-only bots.
* Keeping Stages 5 through 7 with the authoring agent while peers execute Stage 4 satisfies strict GitHub branch protection rules, including *"Require approval of the most recent reviewable push"*, and eliminates author-session confirmation bias.
* Concurrent Issue Agents can claim work, update ownership, and unblock dependent backlog items immediately without needing a separate backlog synchronization GitHub Action.
* Fresh per-stage Copilot CLI sessions and GitHub-backed retry counters prevent context drift, support specialized models per stage, and recover cleanly across agent restarts or host switches.
* Bounded convergence loops and explicit human escalation (`needs-clarification`, `needs-human`, `needs-triage`) prevent infinite token loops while keeping humans in control of ambiguity and prioritization.

### Trade-offs and follow-up work

* Adopting repositories must run at least two Issue Agent instances with distinct `GH_TOKEN` identities (or provide human reviewers) so every PR can be reviewed and approved by a non-author peer, and grant `contents: write` to allow PR branch pushes, merges, and atomic `refs/fabrica/locks/backlog` lease creation.
* Asynchronous peer review introduces a brief pickup latency between PR creation (or feedback fixes) and peer review execution, bounded by `polling.interval_seconds` and peer availability.
* Simultaneous human edits to the central Backlog Issue in the GitHub web UI do not acquire the Git-ref lock; while post-write verification catches and retries overwritten edits, heavy concurrent human restructuring of the table during active agent runs may still require occasional retries.
* The deterministic outer runner itself must be implemented in a chosen runtime stack, and the Backlog Issue markdown table parser/formatter and structured attempt marker comments must follow strict, documented schemas.

## Follow-up decisions

Subsequent ADRs will specify:

* Outer runner implementation language, packaging, and downstream repository adoption model
* Exact Backlog Issue markdown schema, parser tolerance rules, and lock-lease edge-case handling
* Prompt templates, structured output contracts between the outer runner and each Copilot CLI stage, and observability/logging formats (established in [ADR 0003](./0003-stage-prompts-contracts-observability.md))
