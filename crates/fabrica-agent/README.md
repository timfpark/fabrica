---
title: fabrica-agent
description: Implementation crate owning the deterministic Issue Agent polling loop, Stage 1-5 state machine, peer code review, PR convergence loop, and pre-push local verification gate
author: Tim Park
ms.date: 2026-12-10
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

* `runner`: Continuous polling loop, single-cycle `--once` execution, `.fabrica/config.yml` refresh from `origin/main`, Stage 1 Tier 1 resume (interrupted peer reviews, owned issues, actionable authored PRs), Tier 2 peer PR claiming (`review.wait_for_ci`, `review.required_approvals`, claim timeout takeover, two-step verification), Tier 3 CONWIP/prerequisite issue claiming, Stage 2 readiness assessment (all four verdicts), Stage 3 implementation, shared pre-push `checks.local_command` / `ci_fix` gate, PR creation with runner-verified `## Validation`, cumulative per-issue credit budgets, and Human Escalation.
* `stage4`: Stage 4 peer code review in a detached PR `headRefOid` worktree with `--no-custom-instructions` and `origin/main` `scoped_guides`, pre-submit freshness checks, `commit_id`-pinned Reviews API submission with out-of-diff and HTTP `422` `## Findings` folding, multi-approval `needs-review` gating, and bounded `review_failure` retry/escalation.
* `stage5`: Stage 5 bounded PR convergence loop covering 5a feedback assessment/thread replies, 5b CI watch/attribution (`pr_regression`, `inherited_from_main`, `infra_flake`, `unknown`) with `ci_fix` and `gh run rerun --failed`, 5c `origin/main` sync and `conflict_resolution`, pre-push local checks, GitHub-derived retry counters with human `needs-human` reset windows, and PR/issue Human Escalation.
* `local_check`: Deterministic pre-push `checks.local_command` runner using POSIX process-group (`setsid`) timeouts and graceful shutdown teardown with credential-scrubbed child environments.
* `runtime`: Production `AgentRuntimePort` implementation providing UTC clock, randomized claim verification jitter, and shutdown-interruptible sleeps.
