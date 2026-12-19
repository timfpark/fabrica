---
title: "ADR 0026: Concurrent Agent Execution and Deterministic Reconciliation"
description: Let one runner promote unrelated author-owned drafts during long foreground work while preserving single-writer, liveness and delivery guarantees.
ms.date: 2026-12-17
ms.topic: concept
subsystems:
  - agent
  - config
  - observability
  - backlog
---

## Decision summary

* Status: Accepted (2026-12-17); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (concurrent author maintenance and CI eligibility); amends [ADR 0003](./0003-stage-prompts-contracts-observability.md) (reconciliation events and timing); amends [ADR 0013](./0013-runner-process-lifecycle-singleton-locking-and-supervision.md) (task lifetime, fencing and drain); amends [ADR 0020](./0020-native-github-checks-api-and-unified-ci-gating.md) (complete versus absent CI evidence); amends [ADR 0022](./0022-native-pull-request-ergonomics.md) (shared author promotion and race recovery).
* Subsystems: `agent`, `config`, `observability`, `backlog`
* Keep one foreground work cycle and at most one AI session per runner. Give unrelated authored PRs a bounded timer for observation and **only** Draft to Ready promotion. Run liveness deadlines independently of both.
* Serialize by repository and PR, not head. Revalidate GitHub and trusted policy before and after promotion. Ready is not approval, a claim or permission to merge.
* Target **60 seconds from eligible external CI green to Ready** with polling alone. Default to `off`. This is an implementation contract, not a runtime change.

## Why the author must remain responsive

On #969 (issue #860), external CI finished at 20:09:55 UTC. The author was
implementing #973. Ready came at 20:17:04, **429 seconds** later, and a peer
claimed the PR 11 seconds after that. The delay was before review discovery.

At `d6aad2b`, [the loop](../../crates/fabrica-agent/src/runner.rs) awaits
`run_once` before polling again. Tier 1b can resume an issue before Tier 1c
even sees the draft. Tier 1c already checks CI, reloads the PR and calls
[the author's worktree-free transition](../../crates/fabrica-agent/src/draft.rs).
But a 1,800-second implementation or [Stage 5b watch](../../crates/fabrica-agent/src/stage5.rs)
can delay the next cycle. Shortening the 60-second idle sleep cannot fix that.

## One supervisor, three paths

1. **Foreground:** the sole Stage 1 selector. Preserve tier priority, ownership, prerequisites, CONWIP, review and retry budgets. It owns all claims, the only stage session slot, disposable worktrees, publication, convergence, merge and completion. A long operation yields execution time, not its reservation. Do not recursively call `run_once`.
2. **Reconciliation:** one supervised, non-overlapping sweep inside the same continuous runner. Observe only this author's unrelated PRs. Share the Tier 1c promotion function, GitHub identity, limits and cancellation signal. Return coalesced hints keyed by PR to the next foreground boundary, never executable work or new claims. Re-read there under ordinary tier rules. No subprocess for AI, checkout, local checks, push, repair, rerun, review, label edit, backlog edit, sync or merge request.
3. **Liveness:** schedule by independent deadlines, not sweep progress. Reserve execution and transport capacity for shutdown, active review renewal and singleton renewal, ahead of optional reads. Keep blocking Git, checks and child waits off timer workers. Never hold a shared client or scheduler mutex through I/O, sleep or a stage. A stalled PR must not stall renewal.

The [binary](../../crates/fabrica-runner/src/main.rs) already holds a same-host
[instance lock](../../crates/fabrica-runner/src/instance_lock.rs) and runs a
[heartbeat task](../../crates/fabrica-observability/src/heartbeat.rs) (30 seconds
by default; zero disables periodic ticks without a telemetry URL).
[Stage 4](../../crates/fabrica-agent/src/stage4.rs) already renews both identity
types by comment after checking the claim, at half the 2,100-second default
timeout, less elapsed claim age on resume, across attempts and backoff.
Keep that timer attached to the foreground claim, not a second claimant.
Loss or unverifiable ownership prevents submission; join the attempt and discard
stale output. A heartbeat reports the foreground snapshot, not authority.

The cross-host runner lease in ADR 0013 (#446, #447) is **not shipped**.
Until it is, enable writes only for a single host per `(repo, agent)` with
a shared OS lock directory and no overlapping replicas; otherwise stay off
or observe. Neither a local mutex nor a heartbeat fences another host.
When available, require that lease for distributed operation: 180-second TTL
(clamped to 60–900), 60-second renewal by default, strictly below half the
TTL. Use server time, fast-forward CAS and the remaining-TTL margin (default
10 seconds). Reserve renewal independently; stop admitting writes if ownership
is uncertain. A missing ref, rejected CAS or exhausted margin is lease loss.

### Mutation authority, failure and recovery

| Operation                    | Writer or reader                            | Failure and recovery                                            |
|------------------------------|---------------------------------------------|-----------------------------------------------------------------|
| Selection, issue or PR claim | Foreground only                             | Recheck ownership; contention skips, never steals.              |
| Head CI and PR observation   | Either path, shared read budget             | Incomplete means unknown. Defer; never repair from a hint.      |
| Queued Draft to Ready        | Author, either path under the same guard    | Read back even on timeout. Quarantine a race, never invert it.  |
| Rework, Draft, sync or rerun | Foreground author, including server sync    | Refresh Stage 5 and attempt counts; no duplicate pending write. |
| Merge admission or dispatch  | Foreground author only after fresh 6a       | Recover by GitHub state, not another submission.                |
| Confirmed completion         | Foreground author only                      | Verify identity; resume missing idempotent steps.               |
| Stage 7 and filings          | Foreground only after durable checkpoint    | Interrupted follow-up is reported, not replayed.                |
| Renewal                      | Existing holder on its own deadline         | Fence the affected claim or the entire runner on loss.          |

Use a process-wide exclusive reservation keyed by canonical `(repo, PR number)`
across **both** paths, including Tier 1c, review, pushes, handoff and cleanup.
Reserve the foreground issue before work, then its PR before publication
becomes visible to the sweep; exclude the linked issue as well. Unknown or
ambiguous linkage is not unrelated. Hold through the whole operation including
post-write verification, not just the HTTP call. A new head cannot bypass it.
Foreground waiters have priority: skip busy keys without waiting, cancel
uncommitted reads, and let an in-flight write settle before handoff. Invalidate
old snapshots on every handoff. Never wait for a PR while holding a backlog lock.

## Promotion protocol

### Eligibility and policy

Use immutable, versioned policy snapshots. Today Stage 1 reloads
`origin/<default>` once per cycle unless given an explicit config path.
During a long cycle, resolve the trusted default ref and config blob through
GitHub without changing a checkout. Cache parsed policy by blob identity;
validate a change before atomic publication. Preserve CLI over environment
over file over defaults, explicit operator file selection (pin until restart),
capability checks and startup-only identity settings. Never read policy from
the PR. Watch for disablement even during AI. A changed generation cancels
pending decisions; a missing, invalid or unreadable expected source suspends
writes, reports why and requires successful reload. Do not continue on stale
permission. Foreground stages retain their inputs but revalidate policy before
publication; restart selection on incompatible changes.

For an enabled promotion require all of the following:

* Open, same-repository PR authored by the authenticated runner, unchanged node, branch, exact head `H` and resolved default target. Require an open, uniquely verified linked issue and current author ownership. Never substitute a peer for an offline author.
* `review.draft_pr_lifecycle` and `review.wait_for_ci` on, Draft supported, `needs-review` present, no rework, pending delivery, blocking review or human pause. Check **both** entities for `needs-human` and `needs-clarification`. Never clear a hold, restore a removed queue label or undo a human re-draft. Preserve `require-human-merge` and reserved-path gates for 6a; review is not sign-off.
* Establish runner intent from the verified author trace, publication into the CI-wait queue and GitHub history. On restart reconstruct from the authored PR, closing reference, original draft or author conversion and queue events. A later human conversion, withdrawal or uncertain history stops automatic promotion. Do not infer intent from authorship or label alone. A manual release requires fresh eligibility.

Apply [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md)
without new markers. Strip fenced and indented code, blockquotes and multiline
HTML comments with the shared parser. Verify Tier 1 actor, actual author,
surface, repository, trace, entity and SHA lineage; human commands require a
non-agent, non-bot user with live `write`, `maintain` or `admin`. Ignore invalid
or out-of-scope markers with redacted `marker.rejected` reasons. Only the
authoritative Backlog Issue body supplies delimiters; invalid ones fail schema
validation. Peers use author-published GitHub evidence, not the scheduler or
author disk. Keep [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md)
baselines on a checkout of independently computed `effective_base_sha`
(merge base of trusted target and `H`), never PR-supplied policy.

### Absence is not a green result

Today [the summary](../../crates/fabrica-core/src/convergence.rs) returns
`Passed` for zero external checks, while [Stage 6a](../../crates/fabrica-agent/src/stage6_7.rs)
rejects empty or shrinking evidence. Do not use the summary alone. In enabled
repositories use one evidence rule across foreground and concurrent promotion,
CI-gated peer claim and submission, and Stage 5b. Do not let foreground fallback
bypass it.

* Require trusted `reconciliation.ci` to be either a nonempty list of expected `(kind, name)` contexts or explicit `none` for a repository deliberately running no external CI. Validate against configured sources and known required contexts; reject conflicts, duplicates and blank names. Omission is not `none`: observe reports missing policy and enabled fails preflight. Do not infer requirements from a previous PR, workflow filenames, an empty page or elapsed time.
* Read all Check Runs and, when configured, combined Commit Status pages on `H`. Exclude `fabrica/*` **Check Runs**, not same-named statuses. Use ADR 0020 latest per kind and trimmed case-insensitive name. Require every expected and previously observed context on this head plus any additional results to be present, terminal and passing (`success`, `neutral`, `skipped` for runs; `success` for statuses). Apply the same expected set at both uncached Stage 6a reads. Respect rerun freshness. Pending, absent, malformed, vanished or failed evidence cannot promote. Route failures and the existing 1,800-second CI timeout to the foreground; never reset the deadline by polling.
* A configured source denied access, partial pagination, stale cache or unknown conclusion is not absence. Keep the existing status-permission warning and compatibility fallback for ordinary observation, but never treat it as complete evidence for the new gate. Operators may explicitly disable status reads only if no status is required.
* With `none`, complete, successful reads returning zero external results permit review as **not applicable**, never a synthetic pass. Unexpected external CI invalidates that assumption; hold for policy correction. `wait_for_ci: false` retains foreground opening without waiting, not an exemption from merge checks. Keep Stage 6a's nonempty, nonshrinking exact-head evidence requirement for automated dispatch; no-CI repositories use human merge, not a new bypass.

### The Ready write is not compare-and-swap

1. Use conditional reads for screening. Under the reservation refresh CI uncached, verify history, issue, policy and live PR immediately before dispatch. Compare the whole eligibility tuple, not just `H`. Check cancellation, singleton, budget and generation again. Discard any mismatch. Reserve read-back capacity **before** writing.
2. Call [GitHub's Ready mutation](https://docs.github.com/en/graphql/reference/input-objects#markpullrequestreadyforreviewinput) once with the PR node ID. There is **no expected SHA**. A push, policy change or hold can still race the last read. Disable transparent mutation retries. A success response, already-Ready error or `clientMutationId` does not prove which head became Ready.
3. Re-read uncached PR, issue, policy and CI after success, error, partial response or timeout. Confirm Ready only for the same eligible head. If already Ready on recovery, reconcile without another call or duplicate transition event. A new head invalidates old evidence. Never blindly convert back: that mutation is also unpinned and could undo human work. Record possible premature notification, suppress dependent actions and send the discrepancy to foreground reconciliation. Peers and 6a independently reload live gates; a notification cannot be recalled.
4. If read-back fails, keep the key observation-only. After cooldown or restart read GitHub first, including intervening transitions. Retry only a confirmed unchanged, still-author-intended Draft after a definitive non-application and full revalidation. An unresolved outcome or conflicting human action requires operator reconciliation, not a retry loop. No exactly-once network claim.

## Bounded scheduling and request cost

At `d6aad2b` the last 20 first-parent revisions of `origin/main` each declared
seven jobs in [CI](../../.github/workflows/ci.yml) and a 5,024-byte
[config](../../.fabrica/config.yml). The configured caps are two active issues
per agent and four across the repository. These are sizing observations, not
a guarantee of seven results or a limit on open PRs. In the
[adapter](../../crates/fabrica-github/src/gh.rs) CI pages hold 100 items per
source. The pagination fixtures include a second-page failure and a one-run,
two-status-page read costing three requests. A full open-PR list also hydrates
closing references in batches of 20; do **not** run that unbounded scan per tick.

* Seed from foreground discovery and publication. Every 30 seconds by default (the CI poll interval, never faster than 30 seconds), read at most one conditional 100-PR open-list page without bulk hydration and one trusted policy probe. Rotate pages, restart at the end, deduplicate by PR and replace stale heads. Keep at most one page of pending keys; pause page intake until there is space, leaving excess work to foreground discovery. Process at most two due keys, oldest unserved first with rotating ties. Advance on failure, contention or deferral too. Requeue repeats at the tail; a hot key cannot monopolize the queue. Closed or ineligible entries drop out. Hints coalesce, never multiply work.
* In the common pending case, two fixed reads plus two CI sources per head give `2 + 2 × 2 = 6` requests per sweep, **720/hour** at 120 sweeps, counting even `304`s. With no candidates, at most 240/hour. Share compatible in-flight reads with foreground polling, never a cached result for a write fence.
* Allow 15 additional calls per green candidate: two uncached CI reads, one history page, one issue read, two PR calls (REST and GraphQL), one policy probe, one mutation, then two PR, one issue, one policy, two CI and one history read. Thus at most **36 requests per sweep**, two mutations, one in-flight reconciliation request at a time. Cap the path at **1,200 requests per rolling hour** per runner, not `36 × 120`. That leaves 480 calls above the pending example (32 full transitions), and at least 3,800 of a nominal 5,000-request REST installation allowance before other users. This is a call budget, not a claim that GraphQL costs one point.
* Charge every page, fallback, policy fetch, token refresh, retry, hint and failed attempt before I/O. Track actual REST and GraphQL cost and reset separately across paths; the smaller available allowance wins. Reserve at least 25 remaining units per resource for foreground and liveness, honor higher renewal needs and shared-identity consumption, and suspend on unknown quota until a normal read restores it. Never bypass secondary limits. More pages or changed policy must fit the same budget; never truncate evidence to fit. Defer oversized keys to ordinary foreground pagination (adapter ceiling 50 pages); incomplete evidence still fails closed.
* Stagger initial ticks, then use absolute deadlines. Bound a sweep to 25 seconds, including read-back; cancel overdue reads, classify an outstanding write as uncertain and skip missed ticks rather than catch up. Record last attempt and next due time before I/O, even on errors. On transient failure wait at least one interval, doubling to 5 minutes plus positive jitter; reset on complete success. For throttling honor the longer of this delay, `Retry-After`, applicable reset and shared adapter backoff. The [adapter's](../../crates/fabrica-core/src/http.rs) 120-second sleep cap is not permission to resume early. Count its retries (at most three) inside the same limits or defer instead. Permanent permission or policy errors stop writes until corrected. Do not consume stage retries or AI credits.

Polling needs no telemetry service, ledger, webhook or new credential.
[ADR 0024](./0024-github-app-webhooks.md) is unchanged: future advisory hints
may wake idle discovery or a matching Stage 5b wait, never start a cycle during
active work. Preserve one extra poll per interval, normal deadlines, shutdown
priority and all cooldowns. No hint, missing delivery or dashboard event
authorizes a transition.

## Completion, shutdown and recovery

Preserve [ADR 0023](./0023-native-merge-and-branch-updates.md), including for
future delegated operations. Current direct merge stays foreground. Observe
pending work in all states on foreground recovery before resuming an issue.
Only the author can sync, withdraw or dispatch after the applicable fresh
gates; never re-enqueue an ejected head. A queue entry, accepted request,
closed issue, missing branch or synthetic telemetry milestone is not delivery.

* Verify GitHub merge state, time, target, PR head and actual merge commit. Key completion by **`(repo, PR, merge commit)`**, not head, group SHA or run ID. Reuse stable event IDs. Confirm branch ownership before deletion, issue linkage and completed disposition before backlog completion. A closed unmerged PR or mismatch goes to foreground resolution.
* Preserve [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md): take the backlog lease for **one mutation only**, re-read, patch surgically, fence SHA and remaining TTL, verify and release only the matching SHA. Never span CI, AI or another operation. Loss stops that edit, not the runner. Tier 3 closed-row repair (up to three rows per cycle) may satisfy the edit but never owns Stage 7.
* Persist and verify the author-owned `followup` checkpoint before Stage 7. An interrupted `followup` without `done` means `completed_followup_skipped`: report partial filings for human review, **never replay**. Finish `issue.completed`, persist `done`, then remove pending indexing. Replay only missing idempotent cleanup. Keep ADR 0023's GitHub checkpoints, not an in-memory hint, as recovery authority.

`--once` runs one foreground cycle with normal liveness, no sweep or extra
selection. It remains incompatible with `--exit-on-main-update`. For an update,
check only after a completed cycle or idle poll, never mid-stage. Close
admission, cancel optional reads, settle bounded writes or flag uncertainty,
join tasks and finish cleanup before releasing the singleton. Keep renewals
alive through drain while still entitled. No active worktree, backlog lease
or pending local writer may cross exit `75`. On SIGINT/SIGTERM propagate
cancellation to waits and children, reap and drain (`0`, also clean one-shot).
On singleton loss immediately fence **both** paths, cancel children, discard
results, allow no further work writes and exit `1` even if updating. Never
release a successor's lock. Duplicate startup exits `78` before work.

## Delivery, measurement and rollback

1. **Concurrent reconciliation and faster convergence.** Implement shared guards, freshness and CI policy, bounded polling, independent deadlines and telemetry. Roll out version 1 `reconciliation.mode: off | observe | enabled` (default `off`; reject unknown values). Off retains the serial runner with no extra polling. Observe runs the bounded reads and records would-promote or skip decisions without changing foreground behavior or writing. Compare with live foreground decisions before enabling one author, then expand only after the scenarios below pass. Upgrade all peers before enabling the new CI rule.
2. **Recoverable delivery.** Integrate the same foreground reservation and drain with ADR 0023 pending discovery, confirmed completion and non-replayable follow-up. Prove crash recovery before opting into delegated modes. This does not move merge or completion into the sweep. Neither milestone requires webhook delivery or grants new permissions.

Emit additive `reconciliation.attempt` and `reconciliation.result` NDJSON under
`telemetry_schema_version: 1` with run, repo, author, PR, issue trace when
verified, head, policy revision, mode, outcome/reason, queue age, duration,
requests, rate delay and timestamps. Redact as in ADR 0003. Do not fabricate
stage transitions, `work.claimed`, CI durations or foreground heartbeat changes.
Keep `pr.draft_state_changed` for verified changes only. Track failures,
unknown times, skipped keys, renewal lateness and budget exhaustion separately.

Measure per eligible head from the latest decisive external completion
(`completed_at` or status update) to GitHub's Ready event, not the first poll
or peer claim. Report p50, p95, misses over 60 seconds and outstanding overdue
heads; separate unknown timestamps, no-CI, holds, offline and throttled time.
Normal means a live author, stable eligible head and policy, default cadence,
one-page reads, at most two due keys, sufficient quota and requests completing
within the sweep deadline. The 30-second interval plus 25-second sweep leaves
five seconds of margin. Verify with a controlled clock and recorded GitHub calls:

* **Busy or unavailable author:** replay #969 during an unrelated 1,800-second AI session with telemetry disconnected. Ready by 20:10:55 UTC, one session, zero peer promotions. Stop the author instead: no substitute writer; on restart revalidate within one sweep and report the offline delay separately.
* **Absent CI:** empty, self-only, partial, denied or disappearing expected evidence produces zero promotions and peer claims. Explicit `none` with complete empty reads permits review but zero automatic merges.
* **Stale head or hold:** switch heads, policy or issue hold before dispatch: zero writes. Race the mutation instead: at most one call, no verified success for the stale head, no automatic inverse. Drop the response after success: read-back finds Ready with no repeat.
* **Competing work:** contend foreground sync and promotion on one PR while another is green. Maximum one writer per PR, no missed heartbeat or claim deadline, the free PR meets 60 seconds. Inject pagination and throttling: stay within both caps, rotate and defer without a partial pass.
* **Confirmed merge:** replay a lost merge response and duplicate observations after branch deletion. One logical completion, one verified backlog outcome and at most one Stage 7 launch. Crash after `followup`: zero relaunches. Closed unmerged: zero completions.

Roll back to `observe` or `off` on unsafe disagreement, missed renewals or
quota pressure. Invalidate pending decisions and drain as above. Inspect
ambiguous writes in GitHub; do not revert Ready, abandon accepted deliveries
or reset attempts. Drain delegated operations before downgrading binaries.

## Alternatives and consequences

A second runner or independent selector duplicates ownership and credit
decisions. Peer promotion breaks author intent when the author is offline.
A webhook-only solution misses polling installations and cannot unblock a
busy serial loop. Background sync or merge would duplicate verification,
retry and human-gate machinery. Accept extra bounded reads, possible stale
notifications and slower progress under overload instead. GitHub still runs
CI and enforces protection; only the next foreground decision can advance delivery.
