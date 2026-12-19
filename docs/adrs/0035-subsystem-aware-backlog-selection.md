---
title: "ADR 0035: Subsystem-Aware Backlog Selection"
description: Test whether spreading work across subsystems increases merged PRs per day without starving higher-priority issues.
ms.date: 2026-12-18
ms.topic: concept
subsystems:
  - agent
  - backlog
  - config
  - observability
---

## Decision summary

* Status: Accepted (2026-12-18); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (optional Stage 1 Tier 3 selection), amends [ADR 0003](./0003-stage-prompts-contracts-observability.md) (report reordered claims) and amends [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) (recheck preferred claims under the existing lease).
* Subsystems: `agent`, `backlog`, `config`, `observability`
* Keep human priority by default (`off`). In `prefer`, choose the first of up to five eligible issues that shares subsystems with the fewest owned issues.
* Allow repeated deferrals only while every issue passed over is below a shared queue-age limit. Missing evidence restores human priority.
* Test `prefer` directly in Fabrica against the preceding `off` period. Judge success by merged PRs per day, not predicted conflicts. This decision does not change the runner or enable the experiment.

## Why count overlapping issues?

At `7839fb6`, the [runner](../../crates/fabrica-agent/src/runner.rs) takes
the first eligible issue in human priority order. The [backlog](../../crates/fabrica-core/src/backlog.rs)
already records `Subsystems` and `Owner`. We can spread concurrent work
across subsystems without asking anyone to forecast files.

In a December 18 snapshot of [Fabrica's backlog](https://github.com/timfpark/fabrica/issues/1),
all four owned rows included `observability`. Only three of 136 unowned rows
shared no tags with active work, even before eligibility checks. Requiring
zero overlap would discard useful choices. A shared tag suggests contention;
it does not prove a dependency or a merge conflict.

## Selection rule

The future `backlog.conflict_policy` setting on `origin/<default>` accepts
only `off` (default) or `prefer`. `off` uses today's claim order with no
extra scheduling reads or writes. Start with the central Backlog Issue;
on other backends report the limitation and use ordinary priority.

Only Stage 1 Tier 3 changes. Keep owned work, peer review, split handling,
closed-row reconciliation and capacity checks in their existing order.
Under [ADR 0028](./0028-composable-workflow-topologies.md), the source
supplies the data, deterministic Rust in `feature_delivery` selects work
and the runtime enforces deadlines and cancellation.

1. In human priority order, take the first **five eligible issues** or all if fewer. Keep the normal live checks for prerequisites, labels, ownership, assignees and linked open PRs. Never look for a sixth option.
2. For each candidate, count distinct owned backlog issues sharing at least one subsystem, including this agent's other work. Compare parsed tags as case-insensitive sets. Count each owned issue once, even if several tags match. Carry the owned rows' tags from the same backlog read. PR-only work still counts toward the repository concurrency cap, not the score.
3. Choose the **lowest count**, breaking ties by human priority. If any candidate or owned row lacks usable tags, or the ownership inventory is incomplete, use ordinary priority. A failed mandatory eligibility check never authorizes a claim.
4. If the choice would pass other issues, check their ages before claiming. If **any** is at or above the limit, or its age is unknown, take the first eligible issue instead. Never wait for a better choice.

For example, with scores `[3, 2, 1, 1, 3]`, take the third issue, not the
second or fourth. If either of the first two has reached the age limit,
take the first. If all five score three, take the first immediately.

### Bound the wait, not the number of deferrals

Use GitHub server time since the latest removal of `needs-triage`, the
[triage timestamp](../../crates/fabrica-github/src/agent_adapter.rs) already
used for claim reporting. Read it only for issues a preference would skip
(at most four), outside the lease. Missing, future or unverifiable timestamps
are unknown; never substitute issue creation time. On timeout or rate
pressure abandon the preference and respect normal backoff.

All hosts use the same positive `backlog.max_deferral_age_seconds`, required
for `prefer` and fixed from the baseline below. Repeated skips, restarts
and reordering do not reset the clock. The limit prevents further bypasses;
it cannot guarantee a start time when prerequisites or capacity block work.
No counters, permanent Git refs or second queue are needed.

### Preserve the claim protocol

Make at most one preferred attempt per poll. Follow [ADR 0006](./0006-github-app-agent-identities.md):
users tentatively self-assign only the target and verify sole ownership;
Apps never self-assign. Under `refs/fabrica/locks/backlog`, recheck policy,
priority, eligibility, ownership, tags and both capacity limits. Discount
only this attempt's tentative assignment when reconstructing the choice.
Recheck the age limit at the server-time fence before each write, including
any verification retry. Keep ADR 0004's lease bounds, surgical update,
semantic verification and matching-SHA release.

If two hosts choose the same issue, the second must abandon its stale choice
when it sees the first host's claim. On a definite loss or changed inputs,
undo only this attempt's user assignment, report the loss and restart at
Tier 1 with fresh state. If the write outcome is uncertain, reconcile before
rollback or dispatch. Only verified ownership permits Stage 2.

## Production experiment

1. **Baseline:** After upgrading the pool, run Fabrica with `off` for 14 full UTC days. Set the age limit to the measured P95 from verified triage to first Tier 3 claim in this period, rounded up to whole seconds. Without a reliable positive baseline, stay `off`. No runner consults telemetry to choose work.
2. **Trial:** With human approval, switch the whole pool directly to `prefer` for the next 14 full UTC days. Keep fleet size, concurrency caps and merge policy fixed. No new GitHub permissions, provisioning or service are required.
3. **Compare:** Use [ADR 0032's verified merge cohort](./0032-delivery-efficiency-analytics.md#populations-and-evidence) for `feature_delivery` in the same repository. Count each `(repo, PR)` once, regardless of linked issues, in the period containing GitHub's `merged_at`. Include both human and autonomous merges. Divide each period's verified count by 14 elapsed days.

Report missing or unverifiable merge evidence separately. Never substitute
close, update or ingestion time for `merged_at`. Report counts and note
carryover, changes in work mix, staffing or outages. A before-and-after
difference is evidence for a decision, not proof of causation.

Track P95 triage-to-first-claim wait, the oldest still-waiting eligible
issue and period credits per merge alongside throughput. On verified Tier 3
`work.claimed` events record the policy and whether the target differed
from the first eligible issue in the same scan. Report reordered claims
as a percentage of all successful Tier 3 claims, including fallbacks in
the denominator. Missing observations are unknown, not zero. Keep the
[telemetry store](./0007-telemetry-database-state-ledger-and-outbox.md)
and dashboard contracts unchanged.

Revert the pool to `off` on ownership or priority violations, worsening
waits or cost, or lower throughput. Discard pending preferences and finish
verified work normally. If the comparison is inconclusive or almost no
claims changed, return to `off` rather than expanding. Keep `prefer` only
after human review of a throughput gain without those regressions.

## Alternatives

Strict priority remains the fallback. Defer PR file analysis, AI path
estimates and historical conflict modelling until production results
justify the extra reads, latency or cost. No model ranks or claims work.
