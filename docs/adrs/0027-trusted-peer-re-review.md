---
title: "ADR 0027: Trusted Peer Re-review and Targeted Dismissal"
description: Let independent pool agents verify fixes without treating an approval as a dismissal
ms.date: 2026-12-17
ms.topic: concept
subsystems:
  - agent
  - observability
---

## Decision summary

* Status: Accepted (2026-12-17); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (claim routing and feedback recovery), amends [ADR 0003](./0003-stage-prompts-contracts-observability.md) (review completion and dismissal telemetry), and amends [ADR 0025](./0025-peer-finding-verification.md) (use validated evidence during the same review); amended 2026-12-18 by [ADR 0029](./0029-bounded-peer-verification.md).
* Subsystems: `agent`, `observability`
* A trusted non-author can take an open review slot on a corrected head. The original reviewer remains eligible even at quorum. Never preempt a live claim.
* Only the substitute, while still holding the claim, may dismiss the exact earlier pool reviews verified in its own newly published approval. An approval alone never clears another reviewer's objection.

## Context

On #968 an available peer deferred for almost six minutes because the original
reviewer was busy. Routing only to that reviewer avoids the failure in #421
but needlessly serializes the work. Counting another approval as a resolution
would lose the original objections. Instead use GitHub's individual review
IDs and audited [single-review dismissal](../operations.md#review-dismissal-access).

## Decision

Stage 1 uses the normal Ready, `needs-review`, pause, CI and claim checks.
Both the substitute and each target must be explicitly listed pool agents.
A bot suffix can keep the queue open but cannot authorize dismissal. For
substitution, require earlier, submitted pool reviews on different commits.
Do not start another substitution if a pool peer already approved this head.
The original reviewer can still supersede its own request normally.

Stage 4 uses ADR 0025's complete GitHub inventories, diff against the unique
merge base of the trusted base branch and the detached head, existing prompt
budgets and all-or-nothing validation. No author disk, new marker, extra AI
pass or anti-weakening baseline is involved. A repair, generic approval or
unresolved finding cannot authorize a write.

Hold the claim after the Reviews API returns the approval ID. For each distinct
target, compare fresh history with the verified input, allowing only the new
approval and previously confirmed dismissals. Check the approval's ID, actor,
head, state, order and published evidence. Recheck repository-sourced pool
trust, PR eligibility, CI, claim and conversation. The substitute's GitHub
adapter independently checks the exact pair and head before a single PUT
and reads them back. There is no atomic head condition on this endpoint.
Stop on uncertainty and never retarget or replay the write.

Re-read reviews, PR and claim before queue cleanup. Require the exact dismissed
targets, current approval, no outstanding changes and distinct head quorum.
The GitHub dismissal reason and `review.dismissal` event identify both actors,
review IDs and commits. A failed attempt with a still-live claim gets a PR
recovery note. Existing CI, conversation, reserved-path and merge gates remain.

## Recovery and trade-offs

The extra GitHub reads trade latency for evidence; a concurrent edit may cost
the substitution. On restart, use native state, never parse review prose as
authority. A remaining automated blocker keeps `needs-review` for the original
reviewer or the existing offline timeout. After confirmed dismissal, normal
stale-label reconciliation can finish cleanup. Stage 5a restores a missing
queue label after verified author feedback with no actionable threads and a
remaining automated blocker. It does not dismiss reviews or escalate just
because quorum was reached. Human-only feedback keeps its normal recovery path.
