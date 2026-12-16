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

* `runner`: Continuous polling loop, single-cycle `--once` execution, `.fabrica/config.yml` refresh from `origin/main`, Stage 1 Tier 1 resume (interrupted peer reviews, owned issues, actionable authored PRs, and bounded offline blocking `[bot]` reviewer escalation), Tier 2 peer PR claiming (`review.wait_for_ci`, `review.required_approvals`, active blocking `[bot]` `CHANGES_REQUESTED` re-review routing and `needs-review` preservation, claim timeout takeover, two-step verification), Tier 3 CONWIP/prerequisite issue claiming, Stage 2 readiness assessment (all four verdicts), Stage 3 implementation, shared pre-push `checks.local_command` / `ci_fix` gate, PR creation with runner-verified `## Validation`, cumulative per-issue credit budgets, and Human Escalation.
* `stage4`: Stage 4 peer code review in a detached PR `headRefOid` worktree with `--no-custom-instructions` and `origin/main` `scoped_guides`, pre-submit freshness checks, `commit_id`-pinned Reviews API submission with out-of-diff and HTTP `422` `## Findings` folding, multi-approval and blocking `[bot]` `CHANGES_REQUESTED` `needs-review` gating, and bounded `review_failure` retry/escalation.
* `stage5`: Stage 5 bounded PR convergence loop covering 5a feedback assessment/PR metadata updates/thread replies, 5b CI watch/attribution (`pr_regression`, `inherited_from_main`, `infra_flake`, `unknown`) with `ci_fix` and `gh run rerun --failed`, 5c mergeability checks, `origin/<default>` sync, and `conflict_resolution`, pre-push local checks, GitHub-derived retry counters with human `needs-human` reset windows, and PR/issue Human Escalation.
  * Stage 5c sends cleanly mergeable PRs directly to Stage 6 without spending `sync_attempts` just because `origin/<default>` advanced. It syncs for GitHub conflicts or required updates, or when the base is not an ancestor and mergeability remains unknown after polling or Stage 6b rejected that head with `BaseConflictOrOutOfDate`. Actual conflicts invoke `conflict_resolution`; after a clean sync, the runner rechecks preserved approvals once when GitHub reports `APPROVED` but review commit IDs still lag the pushed head.
* `stage6_7`: Stage 6 pre-merge verification, human reserved-path (`merge.require_human_paths`) and `require-human-merge` label gate, automated PR merge (`merge.strategy` / `merge.delete_branch`), linked issue close confirmation, locked Backlog completion and prerequisite unblocking, and Stage 7 read-only `followup` discovery (`0..5` `needs-triage` proposals including `conventions`), validation-failure recovery, `issue.completed` lifecycle telemetry, and worktree/branch cleanup.
* `local_check`: Deterministic pre-push `checks.local_command` runner using POSIX process-group (`setsid`) timeouts and graceful shutdown teardown with credential-scrubbed child environments.
* `runtime`: Production `AgentRuntimePort` implementation providing UTC clock, randomized claim verification jitter, and shutdown-interruptible sleeps.

For Stages 2 and 3, `runner` emits `stage.completed` intervals for setup and post-run work (including local `ci_fix`), push, PR creation, backlog update, and cleanup. These intervals exclude Copilot execution, retry backoff, and local check commands.

Stage 5 emits `stage.completed` intervals with neutral (`stage: None`) correlation for pre-dispatch and non-rework orchestration (`setup`, `pre_watch`, `post_watch`, baseline attribution, `InheritedFromMain` recovery, infra-flake reruns, `mergeability`, `merge_retry`) and tags `feedback`, `ci_fix`, or `conflict_resolution` only after entering an actual rework sub-stage (including its push, publication, and escalation work). Remote CI watches, mergeability and approval sleeps, Copilot sessions, and local check commands are excluded from runner time.
