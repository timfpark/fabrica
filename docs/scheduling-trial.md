---
title: Controlled Tier 3 scheduling trial
description: Measure subsystem preference against human priority using verified claims, actual merges and offline examples.
ms.date: 2026-12-19
ms.topic: how-to
---

## Establish the baseline

Use [ADR 0035](./adrs/0035-subsystem-aware-backlog-selection.md) to test one question:
does the same pool merge more delivery PRs per elapsed day without worse waits,
cost or quality? No new provisioning, permissions, telemetry service or dashboard
is required. The runner never reads these measurements to schedule work.

1. Upgrade **all** authors and peers for one repository using the central Backlog Issue.
   Leave `backlog.conflict_policy` omitted or `off`. Keep explicit opt-outs.
   Run `fabrica version` and `fabrica doctor --json` on every host with its normal
   identity and configuration. Check `config_source` and `backlog_conflict_policy`
   against the [trusted policy](./cli.md#backlog-conflict-policy). Resolve stale
   binaries, pinned `--config` files and backend warnings before starting.
2. Save the fleet inventory, models, concurrency limits (including CONWIP), review
   and merge policy. Hold them fixed throughout both periods. Agree on minimum
   sample sizes, coverage, meaningful reordering and gain thresholds **before**
   seeing results. Retain timestamped runner NDJSON from every host, including
   earlier claim history. Check clocks, log gaps and dropped events.
3. Measure `off` for **14 full UTC days**, starting at midnight after upgrade.
   Use half-open windows, for example `[Jan 1, Jan 15)` and `[Jan 15, Jan 29)`.
   Use one repository and `feature_delivery` throughout. Deduplicate identical
   deliveries by `event_id`, investigate conflicting copies and reconcile late
   evidence before comparing. Record the cutoff, source coverage and exclusions
   by reason for each measure. An unknown population is not an empty one.
4. Across hosts, find the **first ever** successful Tier 3 claim per `(repo, issue)`
   before filtering by period or timing evidence. For first claims in the baseline
   use `queue_wait_ms` only with verified `triaged_at` (latest GitHub removal of
   `needs-triage` at claim) and a consistent claim `ts`. Exclude incomplete history,
   ambiguous first claims, missing or future triage, clock errors and creation-time
   fallback. Never replace an unknown first wait with a later reclaim.
5. Sort verified waits and take one-based rank `ceil(0.95 * n)`. Round **that**
   P95 up to whole seconds for `backlog.max_deferral_age_seconds`. Record measured
   waits / all first claims. Without a reliable, positive baseline **stay off**.

## Run only with separate human approval

Only after a human reviews the baseline and approves the change, switch the
**whole pool** to `prefer` with that single fixed limit for the next **14 full
UTC days**. Use the reviewed default-branch config or update and restart every
pinned runner. Recheck doctor for `prefer` and the exact limit. Confirm the
effective policy in live claims on each active host. Never mix modes or count
partial days; if approval or cutover misses the boundary, stay off and use a
fresh contiguous baseline before trying again.

Report these measures side by side, with counts and measured / eligible coverage:

* **Delivery PRs/day (primary):** reconcile trusted delivery evidence with
  GitHub PR number, merge SHA, merger and actual `merged_at` per
  [ADR 0032](./adrs/0032-delivery-efficiency-analytics.md#populations-and-evidence).
  Count distinct `(repo, PR)` once in the merge window, including human, agent
  and queued merges regardless of issue links or start date. Divide by 14,
  including idle days and outages. List unverifiable merges separately. Never
  use close, update, queue, notification or ingestion time.
* **Reordering:** count only `work.claimed` with `tier: 3` and `target_type: issue`
  by claim `ts`. Each verified success counts, including reclaims, ties and
  fallbacks. No polls, proposals, lost attempts, resumes or peer reviews.
  `conflict_policy` is the effective `off` or `prefer`; `reordered` is true only
  when `target_number` differed from the first live-eligible issue in that same
  scan. A preference that fell back to priority is `prefer` and `false`.
  Report true / **all successes**, not true / preferred attempts. Show true,
  false, unknown and policy counts. With missing flags give bounds, not a point
  estimate. Missing logs can also make the denominator unknown.
* **Priority:** repeat the first-claim P95. At the same UTC time daily and at
  each boundary, snapshot all still-waiting eligible rows. Recheck prerequisites,
  holds, ownership, assignees and open PR links. Record the oldest issue and
  GitHub server time minus latest verified triage; compare peak and ending age.
  Report unknown ages and eligibility separately: the oldest known wait is only
  a lower bound if evidence is incomplete. An empty queue has no oldest age.
* **Period credits/merge:** sum final `ai_credits` by `copilot.completed` time
  across all delivery activity, including peers, retries, failures and unfinished
  work. Match expected invocations within runs, counting each once, not stage or
  issue totals. Divide by verified period merges. Show known spend and coverage;
  missing, conflicting, negative or nonfinite usage, incomplete inventories or
  zero merges make the ratio unknown. Explicit zero spend is valid.
* **Quality:** compare available [mature signals](./adrs/0032-delivery-efficiency-analytics.md#5-quality-three-independent-rates-per-100-merges)
  separately: new main CI failures within 24 hours, confirmed regressions and
  verified reverts within seven days. Count distinct affected / mature measured
  PRs by original merge. Use equal follow-up horizons; show pending cases,
  unknowns and missing sources, not clean results inferred from silence.

Record carryover (already open at start and unfinished at end), task size and
subsystem mix, staffing changes, incidents and downtime. Do not infer prevented
conflicts or causation from reordering or a before-and-after difference.

## Stop and decide

Revert the entire pool to `off` immediately for ownership or priority violations,
worse waits, cost or quality, or lower throughput. Also return to `off` for
negligible reordering, no meaningful gain or inconclusive evidence. Discard
pending preferences, reload or restart pinned configurations, verify `off` in
doctor and subsequent claims, and finish verified work normally. Do not clear
ownership or reorder the backlog. Default back to `off` while evidence matures.
Only human review of a credible gain without regressions can retain `prefer`.

## Offline rehearsal

Run `node docs/examples/scheduling-trial.mjs` from the repository root with
Node.js 24 LTS. The [synthetic fixtures and assertions](./examples/scheduling-trial.mjs)
need no credentials or network.

* One of four successes reordered, two did not and one lacks the flag.
  Coverage is 3/4 and the share lies between 25% and 50%. Issue 1 waited
  60.001 seconds. Issue 2 has only a creation-based first wait; its measured
  reclaim cannot repair that gap. Issue 3 was claimed before the window.
  The P95 rounds up to 61 seconds, but 1/2 first waits measured is **not**
  a reliable baseline.
* Two links to PR 7 count once. PR 8 merged just before cutoff; PR 9 belongs
  to the next window. Two verified merges yield 2/14 PRs per day and, with
  30 verified period credits, 15 credits per merge.

For your own offline comparison, prepare `events.ndjson` with runner history
and `merges.json` with an array of verified delivery `{repo, number, merged_at}`
records. Reconcile identities, conflicting records and history first. Remove
`triaged_at` from the analysis copy for unverified waits, **not** the claim.
Use UTC timestamps. Substitute your repository, dates and reconciled period
credit totals (leave `null` where incomplete). The example computes arithmetic,
not evidence completeness or approval.

```bash
node --input-type=module <<'JS'
import { readFileSync } from "node:fs";
import { measure } from "./docs/examples/scheduling-trial.mjs";
const events = readFileSync("events.ndjson", "utf8").trim().split("\n").map(line => JSON.parse(line));
const merges = JSON.parse(readFileSync("merges.json", "utf8"));
for (const [date, credits] of [["2027-01-01", null], ["2027-01-15", null]]) {
  console.log(date, measure("example/demo", date, events, merges, credits));
}
JS
```
