---
title: fabrica-agent
description: Implementation crate owning the deterministic Issue Agent polling loop, Stage 1-3 state machine, and pre-push local verification gate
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

* `runner`: Continuous polling loop, single-cycle `--once` execution, `.fabrica/config.yml` refresh from `origin/main`, Stage 1 Tier 1 resume and Tier 3 CONWIP/prerequisite claiming with two-step sole-ownership verification, Stage 2 readiness assessment (all four verdicts), Stage 3 implementation, pre-push `checks.local_command` / `ci_fix` loop, PR creation with runner-verified `## Validation`, cumulative per-issue credit budgets, and Human Escalation.
* `local_check`: Deterministic pre-push `checks.local_command` runner using POSIX process-group (`setsid`) timeouts and graceful shutdown teardown with credential-scrubbed child environments.
* `runtime`: Production `AgentRuntimePort` implementation providing UTC clock, randomized claim verification jitter, and shutdown-interruptible sleeps.
