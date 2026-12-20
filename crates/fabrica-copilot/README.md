---
title: fabrica-copilot
description: Implementation crate providing the non-interactive Copilot CLI stage harness, ephemeral directories, and bounded repair pass
author: Tim Park
ms.date: 2026-12-19
ms.topic: reference
keywords:
  - rust
  - implementation
  - copilot
  - harness
estimated_reading_time: 1
---

## Overview

* **Crate kind:** Implementation (library only)
* **Workspace dependencies:** `fabrica-core`

`fabrica-copilot` encapsulates non-interactive GitHub Copilot CLI (`copilot`) stage execution per ADR 0003:

* `ephemeral`: RAII mode-`0700` ephemeral stage directories, mode-`0600` `prompt.md`, isolated `GH_CONFIG_DIR` provisioning and unconditional cleanup, and redacted `copilot-logs/` failure retention.
  * Neither the `gh` provisioning process nor the Copilot stage inherits the [wakeup read token](../../docs/cli.md#idle-discovery-wakeups).
* `settings`: `COPILOT_HOME/settings.json` sandbox auth verification (`sandbox.auth.gh: false`, `sandbox.auth.git: false`).
* `harness`: POSIX session/process-group (`setsid`) subprocess launcher, streaming `--output-format json` tool-event telemetry, tool-thrashing early termination, wall-clock timeouts (`SIGTERM` -> 15s -> `SIGKILL`), graceful shutdown cancellation, Git post-condition verification with redacted violation details, cumulative per-issue credit accounting, and single non-mutating output repair pass.
  * The auxiliary `decomposition` and `decomposition_critique` contracts use the same validation context on repair and always require sandboxed, read-only execution without custom instructions.
  * Readiness and its repair use the lower of the global invocation cap and the remaining issue allowance. Drafts, critiques and their repairs also respect the remaining decomposition allowance. Missing or invalid usage blocks the next call that needs that measurement, not an otherwise valid final result.
* `agent_adapter`: Concrete `StageRunnerPort` implementation bridging `CopilotStageHarness` and shutdown cancellation to `fabrica-core` contracts.

For readiness, implementation, and Stage 3 local `ci_fix`, `harness` records `stage.completed` with `phase: harness_setup` through `copilot.invoked`, including ephemeral directory creation, credential acquisition, and `gh` provisioning. This time is separate from the child process duration.

Each `copilot.invoked` has one `copilot.completed` for the primary session, including any repair pass. Spawn failures and shutdowns report `failed` and `cancelled` respectively, with elapsed time and a null exit code. A repair timeout reports `timeout` without changing the stage's schema-error retry policy.

After a repair runs, stage usage and `copilot.completed` report credits only when both invocations have measured credits and the sum is finite. Available token counts and premium requests still contribute to the totals, and the issue budget records each known charge separately.
