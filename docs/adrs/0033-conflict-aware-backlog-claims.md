---
title: "ADR 0033: Conflict-Aware Stage 1 Backlog Claims"
description: Bound when a delivery agent may pass over eligible work, how independent agents enforce fairness and how to evaluate the policy.
ms.date: 2026-12-18
ms.topic: concept
subsystems:
  - agent
  - backlog
  - config
  - observability
---

## Decision summary

* Status: Accepted (2026-12-18); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (optional Tier 3 selection policy), amends [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) (preferred claim preconditions and deferral receipts), amends [ADR 0003](./0003-stage-prompts-contracts-observability.md) (selection and merge observations) and amends [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) (passive claim-cohort evidence).
* Subsystems: `agent`, `backlog`, `config`, `observability`
* Keep human order by default. In `shadow`, measure without changing claims. In `prefer`, look at most five **eligible** items ahead including the first. Pass an exact path overlap only for a clear alternative, at most once per skipped issue across the pool.
* Decide in the delivery runner, not a model or service. Reserve each deferral under the existing claim lease before recording ownership. Uncertain risk means ordinary priority; uncertain eligibility or ownership never authorizes a claim.
* This is a design for human sign-off, not a runtime change. Ship observation first. A successful shadow study permits a limited pilot, not a claim that conflicts were prevented.

## Why intervene at selection?

At `36bce81`, the [runner](../../crates/fabrica-agent/src/runner.rs) takes the
first eligible row that survives live issue and linked-PR checks. Of the last
100 first-parent changes on `origin/main`, 30 touched `crates/fabrica-agent/src/runner.rs`
and 39 touched `crates/fabrica-core/README.md`. Two changes to one file can
merge cleanly. A hot path is a reason to compare ready alternatives, not
evidence of a conflict or a dependency.

### Policy boundary

Add one future version 1 setting, `backlog.conflict_policy: off | shadow | prefer`,
from trusted `origin/<default>`. Omission means `off`; reject unknown values.
Upgrade all runners before adding the key. No PR, issue, model or telemetry
record can enable it. Initially support the central Issue backend only;
retain ordinary selection with a diagnostic on other backends.

* `off`: keep the current scan and claim path. No scheduling reads, predictions, receipts, extra GitHub writes or required service.
* `shadow`: compute and log both choices from the same snapshot. Run the ordinary claim loop unchanged. Never reserve, assign or write because of the recommendation. Read real receipts but do not simulate a second queue: repeated recommendations are not distinct bypasses.
* `prefer`: allow one out-of-order attempt per poll, subject to the tests below. A fallback still belongs to the `prefer` cohort.

Under [ADR 0028](./0028-composable-workflow-topologies.md), the source
supplies candidates and evidence; deterministic Rust in `feature_delivery`
chooses one. The runtime enforces deadlines and cancellation. No new stage,
workflow, background selector or second foreground unit. Preserve owned work,
peer review, split handling, per-agent capacity, closed-row reconciliation
and repository CONWIP checks in their existing order.

## Evidence before taking the lease

Start with the **oldest** item, meaning first in current human priority order,
not earliest creation time. Take up to five survivors of the normal scan,
not five raw rows. Require a unique valid unowned row, satisfied live
[ADR 0019](./0019-native-github-work-graph-and-backlog-backends.md) prerequisites
under the configured source (including cycle checks), open non-PR issue,
no assignee, no blocking label and no verified linked open PR. `Outcome`
prose is not a gate. Never widen the window to replace an unknown prediction.

Compare candidates to **all** active owned rows, including this agent's other
work, and all open PRs targeting the default branch, including Drafts and
PR-only work. Deduplicate by repository and PR number. For a verified link,
replace the issue estimate with the union of its open PR footprints. Do not
guess links from similar titles. An ambiguous link, missing active issue or
incomplete inventory makes the comparison unknown.

1. **Before a PR:** predict from a single optional `## Expected paths` section of the live issue body. Accept a nonempty list of literal repository-relative file paths, one backtick-quoted path per bullet, outside examples and quotes. Require the author and, if edited, the last editor to be verified non-bot, non-agent users with live repository `write`, `maintain` or `admin` access. Unverifiable edit provenance is unknown. Treat paths as data, never commands. Reject the whole list on wildcards, absolute paths, empty or dot segments, backslashes, controls, invalid UTF-8 or overflow. Compare exact case-sensitive Git names, deduplicated. New files are allowed. This is an estimate, not an assertion of coverage.
2. **After a PR:** use GitHub's complete PR file list, including additions, deletions and both names of renames. Check the reported changed-file count, pagination and unchanged base and head before and after reading. Discard patches. Missing rename sources, redaction, truncation, empty results or a moving head invalidate the set; never fall back to an older estimate for an open PR.
3. **Validity:** bind the snapshot to repository, backlog target and order, policy version, default SHA, issue numbers, exact title/body digests, author/editor and permissions, active owners, PR identities and base/head SHAs. Recompute per poll; expire after 60 seconds from the oldest read by monotonic clock, even if unchanged. Edits, permission loss, PR open/close, pushes or base changes invalidate immediately on observation. Never reuse a local cache across restarts. Assignment alone is not a body edit.

Do not trust issue comments, branch-supplied manifests or free-form AI
guesses. A model may help a human draft the list; there is no online model
call or model vote. [ADR 0011](./0011-automated-issue-decomposition.md)'s
`estimated_review_surface` describes size and directories, not verified
files. No change to planning, approval, grooming or child schemas.

No new HTML marker. For existing links and delimiters retain
[ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md):
strip fenced and indented code, blockquotes and multiline comments with the
shared parser; verify runner trust, surface, repository, entity, trace and
lineage. Human commands still require live authorized non-agent users.
Ignore invalid markers with a redacted `marker.rejected` warning and reason
code; invalid delimiters in the authoritative Backlog Issue are schema errors.

### Score and stop

Against the union of active paths, score **2** for any exact match, **1**
for only a common non-root parent directory (immediate parent equality),
otherwise **0**. Use the maximum, not a sum or a probability. No active work
means no preference. Require complete evidence for the active set and the
window. If the first scores 2, take the **first** 0 only if every intervening
item also scores 2 and every skipped item still has its deferral. Thus the
minimum improvement is two points for each bypass. Otherwise take the first:
ties, a one-point improvement, missing evidence and all-high windows never
cause waiting, randomization or a search for a sixth item.

### Work limits

For those 100 changes, `git diff --name-only --no-renames -z` against the
first parent gave median/p95/max counts of 6/16/24 paths and 234/625/903
bytes (nearest ranks). Median time between commits was 662 seconds, but the
fifth percentile was 22 seconds. Allow 32 paths and 4,096 UTF-8 bytes
including separators per footprint, 10 active units and one normal polling
interval of freshness (60 seconds at default). Recheck versions, not just age.

Reuse scan data and batch reads. Budget at most 12 extra read requests and
five seconds total for enrichment per runner per 60 seconds, including
permission and receipt lookups. At the default poll cadence this bounds
additional enrichment to 720 requests/hour per identity before rate backoff;
it is a ceiling, not a quota reservation. Count every page and failed call.
Respect shared rate limits, conditional requests, `Retry-After` and existing
jitter; leave capacity for claims and renewals. Record attempt time before
starting, including failed preflight; persist the cooldown per repository
and identity across local restarts. On missing reliable budget state, wait
one interval before enriching. No inline retry. Cancel on shutdown. On
overflow, timeout or unavailable advisory data, report the reason and use
ordinary selection; a failed mandatory scan is still a failed scan.

## Claim and fairness across hosts

Use one **create-only receipt** per bypassed issue in the same repository:
`refs/fabrica/deferrals/<decimal-issue-number>` pointing at the already
published default SHA. Its existence exhausts that issue's one lifetime
deferral, including reopen, release, reprioritization and policy changes.
There is no owner, ordering, expiry, file list or work to drain in this
namespace. Look up exact keys only. A missing ref on a complete authorized
read is provisional; only a successful atomic create can spend the allowance.
An existing ref of any value vetoes the bypass, never the claim of that issue.

1. Select outside the lease. For a user identity, self-assign **only** the intended target, jitter and verify sole ownership against live assignees and timeline. For an [ADR 0006](./0006-github-app-agent-identities.md) App, never assign the bot. Acquire `refs/fabrica/locks/backlog` with purpose `claim` as usual.
2. For a bypass, under the lease re-read the authoritative backlog and reconstruct the eligible prefix through the target, including previously ineligible rows. Recheck live prerequisites, labels, links, owners, actor eligibility, per-agent limit and fresh distinct owned plus PR-only CONWIP. Only discount this attempt's tentative assignment when reconstructing order; the target must have exactly that sole user or zero assignees for an App. Require unchanged policy, prefix, active inventory and evidence versions, including issue content and PR heads. Check identifiers and digests, never fetch file lists or run inference here. Any mismatch, new higher-tier work observed, uncertainty or expired snapshot cancels this choice.
3. In priority order, `POST /repos/{owner}/{repo}/git/refs` for each skipped issue (at most four). Require `201` and exact ref/SHA read-back for each. Never patch, force, delete or retry a receipt. A collision, partial sequence, ambiguous response or crash spends any created receipts conservatively; it cannot authorize a later bypass. Repeat the live preconditions after reservation, allowing only this attempt's confirmed receipts. Bound the extra critical-section work, including any verification retry, to three batched reads, four creates, four read-backs and four additional lease fences within ten seconds; if it cannot fit, abort.
4. Fence **each** write, including each receipt, on matching lease SHA and GitHub server time with `locks.min_remaining_ttl_seconds` left. Keep ADR 0004's defaults: 60-second TTL (clamp to `[10, max(2 * configured, 300)]`), 5-second stale grace, 10-second write margin, five acquisition attempts with 500–8,000 ms equal-jitter backoff. Surgically set only target `Owner` to the actor and `Outcome` to `In progress`. After 250 ms verify semantically, preserving unrelated edits. For the configured verification retry (default one), repeat all preconditions and fences with the same live lease and confirmed receipts, never reserve again. No second out-of-order choice.
5. Release only the matching lock SHA on every exit. Enter Stage 2 only on verified ownership. On a definite loss, cancellation, exhausted acquisition or failed precondition, undo only this attempt's user assignment once, respecting coordinator rollback. Apps have no assignment to undo. Never clear another owner's row. Emit `work.claim_lost`, surface rollback errors and restart at Tier 1 with fresh reads, not the stale runner-up. Suppress preference on the next attempt after a failed bypass so broken receipt writes cannot stall the queue.

After a lost response to the backlog write, read back before compensating.
Resume an established matching claim through Tier 1; if definitely absent,
roll back as above. On unresolved ownership, stop dispatch and reconcile or
hand off to a human, including a stranded tentative user assignment after
restart. An assignment or receipt alone is not proof the preferred claim
committed. The lease serializes cooperating agents, not human UI saves.

### Worked examples

* **Two hosts:** An active Draft changes `src/parser.rs`. In priority order A predicts `src/parser.rs`, B `docs/cli.md` and C `web/index.ts`. Both hosts see `[2, 0, 0]`. Shadow would still take A. In `prefer`, App X acquires the lease, creates A's receipt and claims B. App Y sees B owned on recheck and abandons its stale choice. Even after both restart, Y cannot jump A for C: A's receipt forces A next if still first and eligible with capacity. If X crashed after reserving but before claiming, A still wins. A competing user who lost sole assignment removes only itself.
* **All high:** An owned issue predicts `src/api.rs`; every one of five candidates includes it. Take the first now, even if a sixth item looks independent. If the active issue instead opens a PR changing only `lib/io.rs`, discard its prediction and recompute next poll. A partial PR listing would restore ordinary order, not a score of zero.

## Measure the decision, not a hypothetical save

Use additive `telemetry_schema_version: 1` NDJSON for `feature_delivery`.
Keep [ADR 0018](./0018-factory-metrics-view-and-backlog-retirement.md)
Factory Metrics, API buckets and phase arithmetic unchanged. Evaluate offline
from authorized runner logs and GitHub history, optionally via passive
ingestion. Never read telemetry to grant a claim.

* Record `selection.evaluated` with decision ID, repository, run, policy revision, mode, time, baseline, bounded candidate IDs/scores, coverage and age, recommendation, fallback/receipt result, requests, bytes and elapsed time. Join actual Tier 3 `work.claimed` by decision ID, capturing mode and time **at successful claim**, issue trace and whether a bypass committed. Keep failures and no-claims for cost and coverage, not as deliveries.
* At first `pr.opened`, bind repository/PR to the unique originating verified claim for that issue and ownership episode. Follow that attribution across agents, restarts, mode switches, pushes, handoffs and reconciled human merges. Do not relabel by merge date, latest configuration or a later reclaim. Missing or ambiguous joins are unknown. Deduplicate by event ID, then by repository/PR for delivery.
* Freeze predictions at decision time. For each unique issue revision use its earliest forecast and compare with the complete first published PR head against its then-base (`effective_base_sha` is their unique merge base). Use the same path and rename rules. Report matched/predicted paths (precision), matched/actual paths (recall) and the same confusion counts for predicted versus actual exact overlap. For that comparison freeze the active membership and observed PR paths; replace active pre-PR estimates with their first published paths too. Missing first heads, changed issue inputs and unevaluable pairs are uncovered, not negatives. Keep private snapshots only for the study; publish counts, not paths, text, diffs or enumerable hashes.
* Pair `sync.started` with `sync.observed` **before** resolution or abort for every [Stage 5c](../../crates/fabrica-agent/src/stage5.rs) merge attempt, keyed by repository, PR, pre-sync head, target SHA and attempt. Count [Git results](../../crates/fabrica-core/src/convergence.rs) `Conflicts` as text and `NonTextualConflicts` as non-text or mixed, even on immediate escalation. `MergedCleanly` and `AlreadyUpToDate` are routine. Behind/dirty hints, sync markers, retries, queue ejections, CI failures and model invocation alone prove neither conflict nor cleanliness. Errors and unobserved server updates are unknown.

Require a complete observation trail from open through confirmed merge:
pair every sync start with its result, reconcile head transitions with GitHub
and require an explicit terminal attempt count, including zero for a known
no-sync delivery. Missing segments, unexplained pushes or unsupported paths
are unmeasured. Report **distinct measured merged PRs with at least one
confirmed conflict / distinct measured merged PRs**. Show text and non-text
subtotals, counting a PR in both if observed separately but once overall.
Also report known conflicts outside coverage and open, abandoned and
escalated work so excluding unresolved conflicts cannot look like success.

### Rollout and stop rules

1. **Calibrate in shadow.** Require at least 100 multi-candidate opportunities and 50 evaluable first heads, at least 80% fully scorable opportunities and 80% forecast follow-through among forecast issues that open PRs. Require path precision and recall each at least 60%, at least 20 predicted overlaps and 70% overlap precision. Show missing reasons, disagreement rate with ordinary priority and score distribution. A shadow difference is not an avoided conflict. Below thresholds or without denominators, stay in shadow or turn off.
2. **Pilot only with human approval.** Pre-register one repository, fixed runner version, pool, caps, merge strategy and study end date. Alternate whole-pool shadow and prefer weeks in balanced order (ABBA, UTC Monday boundaries), not competing modes within one pool. Use equal claim windows and 14 days of follow-up per claim. Compare matched weekday, subsystem, predicted size and concurrency strata with common weights; disclose carryover, staffing, outages and unmatched work. Do not drop fallback claims. Report raw counts and uncertainty alongside adjusted differences, not causal claims from unlike weeks.
3. **Guard delivery.** Compare p50/p95 triage-to-first-claim wait (verified triage time, not creation fallback), oldest still waiting and deferral counts. Report distinct cohort PRs merged within follow-up per staffed runner-hour in the claim window, and separately actual UTC merges per day for floor throughput. Include all attempts, failures and unmerged spend in credits per cohort merge; report extra requests, selection latency, lock hold time and receipt writes separately. No scheduling AI credits. Reconcile against independent GitHub merge inventory and all pool logs. Show numerator, denominator and missing share per arm and measure, including unattributed merges. Missing intervals, timestamps, usage or zero denominators mean unknown, not zero.
4. **Go/no-go.** Require at least 100 measured merges per arm, 95% claim attribution and 90% coverage for each delivery measure per arm, with coverage gaps at most five percentage points. Require at least a 20% relative reduction in conflict rate versus nonzero shadow baseline and a 95% interval for the absolute difference below zero (resample matched time blocks). Permit at most 10% higher p95 wait, 5% lower throughput and 5% higher credits per merge, with no fairness violation, rise in escalation rate or growing oldest-item tail. Sparse blocks, incomparable windows, missing coverage or inconclusive results mean no expansion. Never promote automatically or change the default.

Compute attribution coverage over all in-scope delivery merges independently
enumerated from GitHub, not just those present in logs. For conflicts divide
measured by all attributed cohort merges; for wait and cost divide complete
by all relevant claims, and for throughput divide observed by planned hours.
Report late merges and unfinished claims separately. Never treat a missing
terminal record as a clean PR or an absent cost record as free work.

Stop immediately for ownership or priority violations, lost receipts,
rate pressure or budget breaches. On guardrail regression revert to `off`
across the pool, invalidate pending choices and finish verified claims
normally. Retain receipts and original attribution. Before another pilot,
audit the cause and repeat shadow with human approval.

## Alternatives and operational consequences

* **Strict priority** remains cheap and predictable, and wins whenever evidence is weak. File locks, synthetic prerequisites, automatic reprioritization, stacked PRs and smaller concurrency caps would change delivery semantics to address a probabilistic cost.
* **Local counters or telemetry coordination** lose fairness on restart or require another authority. A central scheduler or mirrored queue would compete with human ordering. A backlog column or comment protocol adds parsing, trust and lost-update risks. A create-only receipt trades permanent, small Git metadata and occasionally unused allowances for atomic exclusion across hosts.
* **AI ranking or wider search** adds latency, spend and an untrusted route to dispatch. Defer richer estimators until the simple predictor demonstrates coverage. Do not relax the eligibility or fairness rules to improve results.

No provisioning for `off` or `shadow`. Before enabling `prefer`, the operator
must approve visible issue-number receipts and verify existing `contents: write`
and create-only behavior on a disposable repository, including a duplicate
create from another identity. No new App permission or background cleanup.
As with backlog refs, trusted repository writers can delete evidence; exclude
the namespace from pruning. Do not pilot where retention or disclosure is
unsafe, including confidential work. On suspected deletion disable preference
until evidence is restored and audited. Future implementation must demonstrate
fresh setup, upgrade preserving opt-outs, no-op rerun, shadow write parity,
two-host races, crash recovery and missing-data accounting before rollout.
