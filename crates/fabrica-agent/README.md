---
title: fabrica-agent
description: Implementation crate owning the deterministic Issue Agent polling loop, Stages 1-7 state machine, peer code review, PR convergence loop, merge/human reserved-path gate, follow-up discovery, and pre-push local verification gate
author: Tim Park
ms.date: 2026-12-11
ms.topic: reference
keywords:
  - rust
  - implementation
  - agent
  - state machine
estimated_reading_time: 1
---

## Overview

* **Crate kind:** Implementation (library only)
* **Workspace dependencies:** `fabrica-core`

`fabrica-agent` owns Fabrica's deterministic Issue Agent orchestration per ADRs 0002, 0003, 0004, and 0005, depending exclusively on `fabrica-core` contract ports so all collaborators are injected from the `fabrica-runner` composition root:

* `runner`: Continuous polling loop, single-cycle `--once` execution, `.fabrica/config.yml` refresh from `origin/main`, Stage 1 Tier 1 resume (interrupted peer reviews, owned issues, actionable authored PRs, and bounded offline reviewer escalation), Tier 2 peer PR claiming (`review.wait_for_ci`, `review.required_approvals`, blocking `CHANGES_REQUESTED` re-review routing and `needs-review` preservation, claim timeout takeover, two-step verification), Tier 3 CONWIP/prerequisite issue claiming, Stage 2 readiness assessment (all four verdicts), Stage 3 implementation, shared pre-push `checks.local_command` / `ci_fix` gate, PR creation with runner-verified `## Validation`, cumulative per-issue credit budgets, and Human Escalation.
  * Stages 1, 4 and 5a treat `[bot]` accounts, the current agent and `agents.trusted_logins` as automated reviewers. Their active change requests keep `needs-review` available for re-review even after approval quorum. Unlisted human blockers still escalate to `needs-human` when Stage 5a makes no new commits and quorum is met.
  * The shared guide loader reads accepted decisions from the `origin/<default>` ADR index, including those outside the issue's subsystems. Review and follow-up reuse their existing changed-file lists. Issue text can rank these summaries, never supply paths to Git.
  * When supplied subsystem tags match no accepted ADR, guide loading emits one `prompt.adr_subsystems_unmatched` warning with `subsystem_count`, never the tags or issue body. Empty input falls back without warning.
  * Human-owner resolution excludes the current agent and all `agents.trusted_logins`, including machine users without a `[bot]` suffix, from issue assignments and human review requests.
  * Stage 1 resumes linked open PRs separately. Before creating a feature worktree, Stage 3 requires confirmation that the canonical issue branch is absent from origin. A collision (`remote_branch_exists`) or lookup error (`remote_branch_lookup_failed`) releases the claim to a human without running implementation or local checks. The later push remains non-force. Collisions and post-push failures (`check_run_publish_failed`, `pr_create_failed`) include the branch, SHA and [recovery steps](../../docs/operations.md#8-stage-6-human-merge-gate-and-human-recovery).
* `draft`: Author-owned Draft PR lifecycle per ADR 0022. With `review.draft_pr_lifecycle` enabled, Stage 3 opens Drafts when waiting for CI, Tier 1c promotes green queued Drafts without a worktree, Stage 5 marks active rework Draft, and Stage 6 ensures Ready state before handoff or merge. Unsupported plans fall back to Ready PRs with one warning per repository per process.
* `stage4`: Stage 4 peer code review in a detached PR `headRefOid` worktree with `--no-custom-instructions` and `origin/main` `scoped_guides`, pre-submit freshness checks, `commit_id`-pinned Reviews API submission with out-of-diff and HTTP `422` `## Findings` folding, `needs-review` gating on approval quorum and automated blockers, and bounded `review_failure` retry/escalation.
  * In `enforce` mode, a failed initial `fabrica/peer-review` write releases the claim and skips Copilot without spending a review retry. If the final write fails after submission, Stage 4 still applies the normal `needs-review` policy and records the review and findings. In either case the reviewer escalates the PR once to `needs-human` with reason `check_run_publish_failed` and resumes polling. It also tries to label the linked issue to free the author's active-issue capacity, leaving the Backlog row intact. A failed issue label emits `review.issue_label_failed` without interrupting the PR handoff.
  * If no review was submitted, Stage 4 tries to cancel the claimed head's Check Run. A failed cancellation emits a redacted `check_run.publish_failed` warning with `conclusion: cancelled`. Stage 4 returns the original outcome or error without another escalation.
  * Before cleanup, Stage 4 verifies optional replacements against the detached file and a single `RIGHT` diff hunk. Invalid replacements emit `review.suggestion_rejected` without losing the finding. Only inline change requests carry native suggestions; approvals and `422` retries show plain code. The runner redacts all review bodies before submission.
* `stage5`: Stage 5 bounded PR convergence loop covering 5a feedback assessment/thread replies, 5b CI watch/attribution (`pr_regression`, `inherited_from_main`, `infra_flake`, `unknown`) with `ci_fix` and `gh run rerun --failed`, 5c mergeability checks, `origin/<default>` sync, and `conflict_resolution`, optional redacted PR title and summary updates in 5a and 5c, pre-push local checks, GitHub-derived retry counters with human `needs-human` reset windows, and PR/issue Human Escalation.
  * Stage 5a can apply verified, non-overlapping suggestions from allowlisted peers outside reserved paths without Copilot when `review.auto_apply_peer_suggestions` and `checks.local_command` are enabled. Failed edits, checks, or commits require a fresh, clean worktree at the original head before Copilot receives the review hints. Human feedback always goes to Copilot.
  * After the default branch recovers, Stage 5b refreshes the PR head and watches external CI before rerunning each still-failing inherited workflow once. It rechecks rejected reruns for concurrent retries or pushes before escalating, without spending a `ci_fix` attempt.
  * If enforced Check Run publication fails after a push, Stage 5 records the feedback, CI fix, or sync attempt on the pushed SHA and finishes feedback replies and dispositions before escalating the PR and issue to `needs-human` with `check_run_publish_failed`. The runner resumes polling without repeating the push.
  * Stage 5c sends cleanly mergeable PRs directly to Stage 6 without spending `sync_attempts` just because `origin/<default>` advanced. It syncs for GitHub conflicts or required updates, or when the base is not an ancestor and mergeability remains unknown after polling or Stage 6b rejected that head with `BaseConflictOrOutOfDate`. Actual conflicts invoke `conflict_resolution`; after a clean sync, the runner rechecks preserved approvals once when GitHub reports `APPROVED` but review commit IDs still lag the pushed head.
* `stage6_7`: Stage 6 pre-merge verification, human reserved-path (`merge.require_human_paths`) and `require-human-merge` label gate, automated PR merge (`merge.strategy` / `merge.delete_branch`), linked issue close confirmation, locked Backlog completion and prerequisite unblocking, and Stage 7 read-only `followup` discovery (`0..5` `needs-triage` proposals including `conventions`), validation-failure recovery, `issue.completed` lifecycle telemetry, and worktree/branch cleanup.
  * Stage 6a excludes the current agent and `agents.trusted_logins` before checking reviewer write access. Pool approvals still count toward the peer quorum but cannot satisfy the human gate.
* `local_check`: Deterministic pre-push `checks.local_command` runner using POSIX process-group (`setsid`) timeouts and graceful shutdown teardown with credential-scrubbed child environments.
* `runtime`: Production `AgentRuntimePort` implementation providing UTC clock, randomized claim verification jitter, and shutdown-interruptible sleeps.
* `review_requests`: ADR 0022 best-effort native review requests for the linked issue's human owner. `review.request_human_reviewers` defaults to `all` (Stage 4 retry exhaustion or Check Run escalation, Stage 5 PR escalation, and Stage 6a handoff). `handoff_only` limits requests to Stage 6a; `off` disables them. Skips and failures emit telemetry without changing issue assignment, labels, comments, or Backlog updates.
* `check_runs`: With verified GitHub App `checks: write` access, Stages 3 and 5 publish `fabrica/local-check` and `fabrica/human-merge-gate` after pushes and link successful publications from PR validation. Only the peer App publishes `fabrica/peer-review` during Stage 4. Stage 6 reconciles live labels and exact-head approval before merge or manual handoff. In `auto`, HTTP 403, 404, or 501 disables further publication for the process. In `enforce`, missing write access is fatal at startup or config reload. If publication fails after a Stage 3 push, the runner leaves the remote branch intact, escalates the issue to `needs-human` with `check_run_publish_failed`, and resumes polling without opening a PR.

Stages 1, 4, 5b, and 6 gate on external Check Runs and Commit Statuses, excluding `fabrica/` Check Runs per ADR 0020. Stage 5b supplies redacted status context to `ci_fix` and escalates external infrastructure flakes with a retrigger URL when available, without spending a fix attempt. `ci.check.completed` distinguishes both kinds and records durations only for Check Runs.

Tier 2 and Stage 5b use only the latest external check per kind and name for `ci.run.completed` intervals on a PR head. Commit Statuses can extend an interval but cannot establish its start. For status-only PRs, Stage 5b measures from the start of its watch. If the latest status completed at or before the watch started, Stage 5b keeps the per-check events but omits `ci.run.completed` and the CI wait metric. Tier 2 omits the interval but still uses the latest completion to measure review queue time.

For Stages 2 and 3, `runner` emits `stage.completed` intervals for setup and post-run work (including local `ci_fix`), push, PR creation, backlog update, and cleanup. These intervals exclude Copilot execution, retry backoff, and local check commands.

Stage 5 reports feedback, CI attribution and reruns, and default-branch sync (`conflict_resolution`) using the same intervals, leaving `stage` unset on shared convergence setup and pre-sync polling phases until a rework stage is entered. Setup is recorded before CI watches begin. Timers stop for remote CI and baseline waits, mergeability polls' idle time, merge retries, and approval-settling sleeps, then resume for active convergence work.

Stages 4, 6, and 7 use the same intervals for review setup and publication, merge eligibility and execution or human handoff, and post-merge backlog preparation, cleanup, follow-up discovery setup, filing, and completion. Timing stops around Copilot attempts and locked backlog mutations so retry and verification sleeps are not billed as runner work. The timeline splits execution at `merged_at`, keeping post-merge work out of Lead Time and Cycle Time.

## Runner tests

Group new runner tests by behavior under `src/runner/tests/`, following [Stage 1 backlog reconciliation](src/runner/tests/backlog_reconciliation.rs). Declare each module inside `#[cfg(test)] mod tests` in [runner.rs](src/runner.rs) and use `use super::*;` to reuse its private doubles and helpers.

For future splits, search `runner.rs` for `stage5a_` (review feedback) or `stage5b_` (CI attribution and retries). Keep test function names so existing substring filters still work.
