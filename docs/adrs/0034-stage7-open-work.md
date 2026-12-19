---
title: "ADR 0034: Stage 7 Open Work Comparison"
description: Compare follow-up candidates with open issues and pull requests before filing for human triage
ms.date: 2026-12-18
ms.topic: concept
subsystems:
  - agent
  - backlog
---

## Decision summary

* Status: Accepted (2026-12-18); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (Stage 7 filing eligibility) and amends [ADR 0003](./0003-stage-prompts-contracts-observability.md) (Stage 7 evidence, proposal disposition and diagnostics).
* Subsystems: `agent`, `backlog`
* Compare candidates with current open issues and PRs in the same read-only session. Only verified distinct work can become a `needs-triage` issue.
* Never sacrifice merge evidence or interpret an incomplete lookup as a clean zero. Keep completion and cleanup independent of discovery.

## Decision

Different merges can rediscover the same work without sharing titles. Searching
only one label misses prioritized or held work. Use the repository REST issues
collection, which includes drafts and other PRs, instead of search indexing or
a new model pass. Bound the uncached list to three single-attempt pages of 100
and 15 seconds. Reject incomplete or inconsistent pages. Exclude the Backlog
Issue and completed pair, not the work items referenced by the backlog.

Recent diffs measured 1,147 bytes (`282660e`) and 116,260 bytes (`5cf28b9`)
against their parents. Keep existing merge budgets first, then fit the entire
index and comparison instructions under `total_prompt_bytes` (196,608 by
default), even with replacement templates. At 279 items, fixed 512-byte excerpts
cost 176,974 rendered bytes, leaving less than the 22,989 bytes needed for the
guide and ADR index alone. Instead, start at 512 UTF-8 bytes per body and
reduce the shared cap to fit the remaining space, measuring the rendered
index including JSON escaping, truncation markers and untrusted framing.
Keep every number and title. If even a 128-byte cap cannot fit, skip rather
than drop items or reduce long bodies to titles and markers. The session can
clarify up to five plausible matches using existing read-only access.

Compare trigger, cause and intended fix. Prefer citing covered numbers in
`summary` over emitting proposals. Within the existing zero-to-five proposal
limit, schema version 1 adds `open_work_check`: file only `distinct`, ignore
`covered`, and skip `unverified` (including a missing field). Consolidate
repetitions in the session and guard exact repeats again in the runner.
The snapshot cannot serialize concurrent discoveries. The runner alone files
for human triage; it does not comment on matches or change prioritization.

Report counts and the redacted summary in `followup.discovery` and skipped
checks in `followup.failed`. Count only eligible, deduplicated proposals in
[completion telemetry](./0003-stage-prompts-contracts-observability.md#stage-7-follow-up-counts).
See [operator verification](../operations.md#checking-stage-7-discovery).
