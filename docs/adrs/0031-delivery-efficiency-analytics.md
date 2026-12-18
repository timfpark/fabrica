---
title: "ADR 0031: Delivery Efficiency Analytics and Incremental Topology Rollout"
description: Define how Issues and Factory Metrics measure delivery, effort, cost, quality and delays before introducing a workflow catalog
ms.date: 2026-12-18
ms.topic: concept
subsystems:
  - observability
  - agent
  - repo
---

## Decision summary

* Status: Accepted (2026-12-18); amends [ADR 0017](./0017-workflow-topology-observability-and-longitudinal-progression.md) (issue-first rollout, attribution and bounded reads before the catalog) and amends [ADR 0018](./0018-factory-metrics-view-and-backlog-retirement.md) (add a delivery scorecard and comparable bottlenecks without redefining operational KPIs).
* Subsystems: `observability`, `agent`, `repo`
* Start with a question an operator can answer from evidence: **where did deliveries spend time and credits, and which changes explain the difference from the previous period?** Show the trace and sortable Issues first, then ranked delays and six objectives in Factory Metrics.
* Use three clocks: activity for capacity and spend, merge for delivered changes, last required merge for original requirements. Publish measured samples and gaps alongside every result. Never add these populations together.
* Retain the read-only descriptors, projections and loop model. Revisit the separate Topology view, observed-workflow discovery and live overlays only after #452.

## Context

On `main`, `fabrica-core` already describes phases, stage visits, transitions
and loop cycles. `IssueLifecycleSummary` carries loop totals; the timeline
adds spans, transitions, cycles and a stage breakdown. The dashboard has an
issue Gantt and four navigation tabs, not a catalog. The issue list uses
effective recency, not arbitrary impact sorts. A graph is not a prerequisite
for finding the longest review queues.

Keep `/v1/kpis/throughput` (inclusive bounds, hour/day/week, merges per
elapsed unit), `/v1/kpis/summary` (including period `total_ai_credits`,
`credits_per_merge`, token measures and existing lifecycle fallback), review
effectiveness, CI baselines and live CONWIP unchanged. Spending this week
divided by merges this week answers a budget question, not what those PRs
cost. The following are **additional** read contracts, not claims that all
the evidence is collected today. This decision changes no runtime or API.

## Populations and evidence

Use authorized repositories, one or all, and `feature_delivery` only. Count
a delivered change once by `(repo, PR)`, not by issue, review, run, webhook
or merge notification. Reconcile trusted runner events with GitHub's PR,
merge SHA, actor and `merged_at`; use GitHub for the actual merge instant,
including handoffs and queued merges. Do not substitute close time, ingestion
time or queue entry. Collapse duplicate issue links; require an unambiguous
owning issue trace for issue-derived measures. A verified merge can count
even when its cycle time or cost cannot. Show open work, current age,
escalations and pending human merges separately, never as completed samples.

* **Merge cohort:** select by merge instant, then read the whole linked history through merge, including work before the window and across claims, hosts and reviewers. Exclude post-merge work, including Stage 7. A filter on author selects the delivery owner, not the merger. An author-model cohort uses the first trusted implementation invocation's model. Missing attribution gets an explicit unknown group. Keep the whole selected PR, including other participants' effort and cost.
* **Activity:** select actual executing agent and recorded invocation model at event time, regardless of outcome. Reviewer activity belongs to the reviewer. A participant search (`any`, `author`, `reviewer` on Issues) can find the same delivery more than once across slices; never sum those slices or present contribution as ownership.
* **Requirement cohort:** select by root repository and final completion, not each child's merge time. Restrict whole-family comparisons to repository scope; allow agent/model contribution breakdowns inside a family, not fractional requirements or a last-child owner. Disable unsupported filters explicitly rather than silently dropping them.

Use idempotent runner `event_id` and stable invocation identity within a run.
Count final usage from `copilot.completed` or equivalent trusted terminal
evidence once, not its transport retries, streamed updates,
stage sums, lifecycle totals or mirrored workflow records. Distinct retries
are real invocations. Require a complete inventory of expected invocations
and final, finite, nonnegative `ai_credits` for a measured cost unit.
An explicit zero is valid. Missing usage, conflicting records, incomplete
history or an ambiguous join are not zero. Never estimate from tokens,
premium requests, elapsed time or a defaulted numeric projection. Keep
known partial sums visible separately. Report actual stage, model, actor
and role per invocation, with unknown dimensions retained so each breakdown
reconciles independently. Do not charge all reviews to the author model.

For every measure return its clock, scope, observation cutoff, evidence
watermark, eligible and measured units, numerator, denominator and exclusions
by reason. Distinguish GitHub-only (`has_runner_telemetry=false`), missing
fields, pending, immature, ambiguous, backfilling and truncated evidence.
A runner event alone does not prove completeness. Keep unknown population
size unknown. Use complete units for that measure only; report coverage
against all candidates, including untracked units. Never fabricate zero
durations or success from silence. Reconcile late records and corrections
by stable identity, recompute affected old buckets and family completions,
and invalidate stale comparisons and cursors, not just today's bucket.

## Explaining elapsed time

Lead runs from issue creation to merge; cycle from first claim to merge,
without resetting on reclaim. Require ordered endpoints. Split spans at
claim, merge and attribution boundaries. The seven exclusive wall-clock
buckets are triage, backlog, active execution, remote CI wait, peer review
queue, human wait and unattributed gaps. Their sum is lead; the post-claim
parts sum to cycle. Pre-claim human wait stays human. Waiting for a reviewer
is not executing a review. Count concurrent work only once on this clock;
summed participant effort can exceed it. Report uncovered time as a gap,
not inferred idle time or model latency.

Use ADR 0017's second partition: pre-claim, first pass, backward loop,
intra-phase loop. After claim the last three sum to cycle. Count
`review_feedback`, `ci_fix` and `conflict_resolution` as backward returns.
A `local_check_retry` on the initial pass owns its intra-phase interval;
inside a backward cycle the enclosing cycle owns the interval and credits.
Retain the nested retry count and duration as diagnostics only. Neither
loop cards nor model time nor post-escalation requeue add another phase.

* **First-pass completion** is the share of fully observed merged deliveries with neither a backward return nor a local retry. **First-review approval** asks whether the first substantive peer verdict approved, among deliveries with a known first verdict. No review is not an approval. A later CI fix can leave the latter true and the former false. Keep the existing model-pair review KPI separate.
* **Rework frequency** is distinct deliveries with a backward return divided by deliveries with complete loop history. Show cycle counts by kind and elapsed backward impact separately. **Rework duration** for the ADR 0018 stack is only backward active execution, CI wait and review queue. Move these milliseconds out of their respective buckets into the eighth bucket exactly once; human waits and gaps stay put. Report total and distribution per measured delivery (including observed zeros), plus affected count. Initial local retries remain in the original stack buckets.

## Factory Metrics scorecard

### 1. Throughput: autonomous merges per active agent-hour

Count distinct verified autonomous merges in the interval, using the
ADR 0018 merger split with known runner/native automated completion versus
human merge evidence. Leave unresolved merger identity unknown. Show both
autonomous share of classified merges and autonomous merges per elapsed
unit for context. An earlier human escalation does not change who merged.

Divide that autonomous count by **measured active agent-hours in the same
interval**, not lifetime hours of the merged PRs. Include author and peer
delivery work, even on not-yet-merged or ultimately unsuccessful changes.
Use trusted execution boundaries or completion minus recorded duration for
model calls and local commands. Exclude heartbeat uptime, idle, polling,
queue, remote CI, human waits and post-merge activity. Clip intervals to
each bucket, union overlaps per stable agent across tasks and selected
repositories, then sum across agents and divide milliseconds by 3,600,000.
Show role totals as overlapping diagnostics, not additive denominators.

At agent scope pair authored merges with that agent's own active delivery
hours including reviews; a review earns no extra merge. Label this a
contribution view, not an individual ranking. No model filter on this ratio:
overlapping commands and mixed-model work have no unique model-hour.
Expose merge and effort contributors separately. Show agent counts,
measured hours and missing intervals; with missing activity coverage or
zero hours withhold the ratio. Zero merges over known positive hours is zero.
Two merges in four agent-hours and four in eight both yield 0.5 per hour:
doubling the fleet can double output without improving productivity.

### 2. Unit economics: credits per delivered PR (#774)

Sum actual pre-merge credits of cost-complete PRs and divide by their
distinct count, human and automated alike, bucketed by merge. Include
uniquely linked readiness, implementation, reviews, corrective work and
failed attempts on the path to that delivery, even before a PR number
exists. Exclude unrelated attempts, abandoned alternative PRs, shared split
planning and follow-up. Require a unique allocation; never replicate one
issue's total onto several PRs. Show measured PRs out of all delivered PRs,
invocation coverage and the credit total beside the mean.

### 3. Business efficiency: credits per original requirement (#975)

The unit is the original business issue `(repo, root issue)`, not a
sub-issue, milestone or proposal. An independently verified unsplit issue
is a singleton. Require evidence of an approved, materialized split, its
complete required membership and disposition per [ADR 0011](./0011-automated-issue-decomposition.md).
Use trusted lineage with [ADR 0019](./0019-native-github-work-graph-and-backlog-backends.md)
native parent links where available. A dependency, title, incidental
sub-issue or unapproved plan cannot establish scope. Native absence on an
opted-out installation is not a contradiction if trusted materialization
is complete.

Consume verified facts, not scraped text. Any marker extraction follows
[ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md):
strip fenced and indented code, blockquotes and multiline HTML comments
with the shared parser; verify trusted runner, surface, repo, entity,
proposal hash and lineage, and authorized non-agent, non-bot human approval
with live write, maintain or admin permission. Ignore invalid evidence
with a warning and structured `marker.rejected` reason; never infer an
independent root from a rejected link.

* Recursively replace a `replace_with_children` parent with its required children. Its administrative closure is not delivery. For `rescope_parent` require the retained parent's delivery **as well as** the required descendants. Deduplicate issues, PRs and invocations across the tree. Require verified delivery of every required member; use the latest required merge, not the split date, first child, root closure or last event.
* Include all unique member delivery costs plus attributable root and intermediate planning, decomposition, critique and revisions leading to that scope, once even if referenced by each child. Count shared readiness only once. Keep unrelated previews outside the family. Missing planning usage invalidates cost coverage, not a proven completion.
* Sum complete family credits divided by distinct cost-complete completed roots. Report completed, measured, pending, ambiguous and excluded roots and member coverage. Keep incomplete families out until complete; list unresolved families separately without inventing a completion date. Conflicting parents, cycles, inaccessible members, shared PRs across roots or unclear replacements require resolution, not arbitrary allocation. Recompute the original cohort on correction.

For example, replace one issue with five required children costing two
credits each. Four merge in April, the last in May. With three planning
credits and one critique credit, that is five PRs at two credits each but
**one May requirement at 14 credits**. April has no completed root. If
retained, a parent merging in June moves completion to June and adds its
own unique cost, not another requirement.

### 4. Waste: rework and other expenditure

For merged PRs with complete cost **and** pass attribution, sum credits
for backward-loop invocations and divide by all delivery credits of those
same PRs. Show absolute credits, share, measured PRs and excluded credits.
Assign by the invocation's stage visit and cycle, not wall-time proration.
If attribution is ambiguous, keep the PR in unit economics when possible
but out of both sides of this ratio. Show initial local retry credits
separately; nested retries are already in backward cost. Zero total credits
means undefined share, not zero percent.

**Activity-time reconciliation (#974)** is a different view. Bucket each
actual charge once at invocation completion, not PR disposition. Within
the period's measured charges apply the first matching class:

1. **Post-merge:** linked work after merge, including follow-up.
2. **Abandoned:** linked to a definitively discarded change, such as a PR closed unmerged without continuation or a requirement cancelled without delivery.
3. **Unsuccessful:** terminal failed or cancelled attempts not recovered into delivery and not already abandoned. A failed check alone is not a terminal outcome.
4. **Delivered:** work linked to completed delivery, including recovered retries and attributable planning.
5. **Pending:** still open, in progress, handed off or awaiting a known resolution.
6. **Unknown:** insufficient, conflicting or unlinked outcome evidence.

Show absolute credits, invocation counts and shares of measured period
credits, plus missing-usage counts per class. Unpriced calls are not
zero-credit unknowns. Reclassify pending spend in its original activity
bucket as evidence arrives. Reconcile to measured activity, explaining
differences in scope, missing data or fallback from operational totals.
Never add this breakdown to merge-cohort rework or family spend.

### 5. Quality: three independent rates per 100 merges

Attribute each outcome to the **original merge**, its author and cohort,
not the observer, fixing PR or detection bucket. For each signal compute
`100 × distinct affected merges / distinct mature measured merges` with
its own denominator. Count a merge at most once per signal; never add the
three rates. Use the same fixed observation horizon across comparison
windows. Show observed positives pending maturity outside the mature rate.

* **Main-branch CI failure:** observe the first 24 hours from merge. Require GitHub Actions/check evidence on the exact resulting default-branch SHA and a known applicable check set. Group duplicates by SHA, workflow and logical job/check (including matrix identity); deduplicate deliveries and reruns. A new failing or timed-out check counts once even if a retry recovers; show recovery separately. Compare with the preceding main result: a continuing identical failure is inherited, not a fresh incident on each red commit. A different failure or recurrence after green is new. Unresolved attribution, a batch SHA without unique attribution, skipped/cancelled-only checks or missing runs are unknown, not green.
* **Confirmed regression:** require an incident or defect explicitly confirmed by an authorized maintainer with a link to the introducing PR/SHA and supporting evidence, such as a reproducer or verified fix. Count confirmations within seven elapsed days of merge. Deduplicate by incident and original merge. Red CI, a new issue, a Stage 7 proposal or a revert alone cannot confirm a regression. A negative requires a covered confirmation source through the deadline; it means no recorded confirmation, not proof of no defect.
* **Seven-day revert:** require a landed default-branch reversal with verified original SHA/PR linkage from GitHub history or an explicitly verified inverse change. Do not infer from titles, unmerged proposals or issue closure. Count one or more such reversals within seven elapsed days once, even if later reapplied. Require complete branch history for a negative.

Use `[merge, merge + horizon)` for each signal. Require the cutoff and
source watermark to reach the end before admitting a sample. Missing
sources after the horizon remain unknown, not immature. Preserve evidence
links and event times; a late import of an in-window event, retraction,
corrected SHA or overturned confirmation revises the original bucket.
A newly confirmed incident outside the horizon stays diagnostic only.
For a Sunday 23:00 UTC merge reverted Monday 01:00, show a pending hit
on Sunday, not Monday. At the following Sunday 23:00 with full history,
include it in Sunday's mature numerator and denominator. To compare recent
quality, offer two adjacent equal windows with the newer ending at the
latest fully observable merge cutoff (source watermark minus horizon).
Display their actual dates; never compare a still-maturing week with a
fully observed one.

### 6. Predictability: cycle tail and human intervention

Report nearest-rank p90 in elapsed time (sorted valid claim-to-merge
durations, one per delivered PR, rank `ceil(0.9 × n)`), with sample count
and missing claims. Divide distinct deliveries with any verified human
intervention by merged deliveries with known intervention history. Use
runner handoffs, escalation events and reconciled GitHub approval/merge
evidence, not current labels or a long wait. Separate required policy
gates, exceptional escalations and other verified manual intervention;
show overlaps. Count the union once. A mandatory gate is not a failure.

## Series, comparisons and drill-down

Apply one contract to all six objectives and their supporting measures:

* Use half-open UTC `[from, to)` for new analytics. Resolve `24h`, `7d` (default), `30d`, `90d` or explicit custom bounds once per snapshot. Group by UTC hour, day, ISO Monday week or calendar month starting on the first. Use real month boundaries, not 30-day months. Clip edge buckets and mark partial intervals. Offer all fitting granularities, including daily, weekly and monthly PR and requirement costs; prefer days over sparse hourly cohorts. Keep empty buckets: zero counts only with coverage, null for missing evidence, empty distributions and undefined ratios.
* Return bucket values **and** a full-window summary from the same underlying observations. Recompute distinct sets, interval unions, total credits, ratios and nearest ranks. Never average bucket means, rates or p90s. For example, one PR costing eight and three costing four each yield `20 / 4 = 5`, not six. Apply the same weighting to roots. Permit selecting a measure and trailing 7- or 30-day view at each bucket end; recompute over that exact interval. Mark insufficient lookback unavailable rather than shortening it. Rolling points overlap and cannot be summed.
* Compare `[from, to)` with `[from - (to - from), from)` under identical filters, definitions, source coverage and maturity rules, not the previous calendar label. Report both samples, absolute change (current minus prior, percentage points for proportions and rates per 100) and relative change (`100 × change / prior` for positive prior). Use native units for count, cost, time and merges/hour differences. A known zero prior permits absolute change only.
* Show raw evidence but no trend for missing denominators, sparse samples (fewer than ten measured units on either side), incomplete observation, immature cohorts, truncation, backfill or changed scope/coverage. Use measured merges for throughput, priced calls for activity and measured roots for family cost. Compare clipped edges only over matching elapsed exposure; a clipped calendar bucket need not invalidate a fully observed requested window. Ten is a display guard, not a significance test. Never claim causality or require #22.

### Bounded reads for #639 and #640

1. **Issues first.** Extend `GET /v1/issues` with ADR 0017's `workflow` and `sort`: `updated_desc` (existing merge/close/update recency), `lead_time_desc`, `cycle_time_desc`, `loop_impact_desc` (exclusive backward plus intra-phase time) and `rework_cycles_desc` (backward count). Preserve status and role filters. Sort globally, unknown last, with `(repo, issue_number)` ties and opaque scope- and sort-bound keyset cursors. Return phase/pass totals and loop summaries in the page, never one trace request per row. Show aligned lead/cycle and pass tracks. On selection use `GET /v1/issues/{issue_number}/timeline` with explicit repo for ordered spans, stage/model evidence, transitions and cycle detail. Keep incomplete traces visibly partial.
2. **Factory Metrics next.** Add a server-side delivery aggregate read under `/v1/kpis/` returning the series, summaries, coverage and comparisons above. Rank phases, stages and named loops in separate lists by total exclusive elapsed contribution descending, stable ID for ties. Show affected/eligible deliveries, frequency, active versus wait time, p90 impact, measured credits and prior change. Keep overlapping diagnostics out of additive totals. Rank across the full selected cohort, not the visible Issues page.
3. **Explain every result.** Each bucket, rank, summary and comparison side carries a scoped contributor query, not an embedded list. Preserve exact bounds, clock, filters, metric, evidence revision and numerator/denominator or exclusion selection in drill-downs. Page contributing issue/PR keys, amounts and reasons, linking to repo-qualified Issues traces and validated GitHub PR/check evidence. Expand roots to members and planning; expose effort intervals separately from merges. Show unlinked residual counts rather than inventing links. Do not apply issue recency to a contribution selected by another clock.

Reuse ADR 0017's 90-day maximum and 10,000-unit ceiling per aggregate read
and ADR 0018's 366-bucket ceiling. Fetch the prior window separately under
the same snapshot; bound rolling lookback within the read. Reject invalid
ranges, excessive bucket counts and mismatched cursors with actionable
`400` errors. Use indexed projections on both stores, not unbounded event
replays or live GitHub fan-out. Count expanded family members against the
budget. On overflow report truncation and evaluated counts, withhold exact
rankings, totals and trends, and invite a narrower query. Page new sorted
and detail reads at 25 by default, 100 maximum per ADR 0017, including
high-cardinality breakdowns and trace evidence; preserve existing unsorted
client behavior. Never silently sample or treat a failed read as empty.

Keep OpenAPI and generated client parity, accessible table equivalents and
strict CSP per [ADR 0009](./0009-webapp-implementation-architecture.md).
Invalidate the whole scoped snapshot on relevant updates; offer refresh
rather than mixing revisions or reordering an inspected page.

## Acceptance examples

* **Cross-window:** an author spends six credits on April 30, a reviewer two on May 1, and the PR merges May 2. Follow-up costs one on May 3. May activity is three; May delivery cost is eight. Filtering May activity to the reviewer gives two, not an authored merge. A 23:30-00:30 active interval contributes half an hour to each UTC day.
* **Nested retry:** a 20-minute feedback cycle contains 12 active minutes (including a four-minute local retry), five CI minutes and three human minutes. Backward elapsed is 20, additive Rework is 17, human wait is three. One backward cycle and one retry are visible; two credits spent on the retry enter backward cost once.
* **Handoff:** a PR claimed at 09:00, escalated at 10:00 and handed off at noon remains pending until a verified human merge at 15:00. Its cycle is six hours, not three. With both an escalation and a required gate it contributes one intervention, one human merge and no autonomous merge.
* **Missing usage:** one PR has four credits, another has two known plus an unpriced review. Report four credits per measured PR, coverage one of two, two partial credits and one missing call. A root requiring both is completed but unpriced. If the review later reports three, revise the original PR cohort to nine credits over two PRs and recompute the root.

## Alternatives, consequences and rollout boundary

A graph-first dashboard would require discovery and live layout before an
operator could inspect a delay. A single spend/merge ratio would be cheaper
but would reward splitting and move costs between cohorts. Browser-side
aggregation over issue pages would bias ranks and percentiles. Prefer the
bounded server reads above, accepting extra projection work, revisable
history and sometimes no publishable trend. Ship measures only when their
evidence and coverage can be explained; missing sources do not justify
inventing proxies.

After #452 reconsider `/v1/topologies`, `/topology`, observed descriptors
and fleet overlays against actual multi-workflow demand. Keep workflow and
unit kind, stable stage/node, edge and loop IDs and descriptor provenance
in the read model so a future catalog can reuse the same contributors
without treating workflow runs as PRs. No new navigation, execution engine,
GitHub writes, runner policy or experiment platform follows from this ADR.
