---
title: "ADR 0031: Backlog Grooming and Human Queue Decisions"
description: Define when a grooming runner may repair the Backlog, how humans decide batched proposals, and how proactive split planning reuses decomposition.
ms.date: 2026-12-18
ms.topic: concept
subsystems:
  - agent
  - backlog
  - config
---

## Decision summary

* Status: Accepted (2026-12-18); amends [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) (guarded prerequisite additions and row permutations), amends [ADR 0011](./0011-automated-issue-decomposition.md) (proactive approval and shared proposal history), and amends [ADR 0028](./0028-composable-workflow-topologies.md) (grooming preview and subsequent opt-in writer).
* Subsystems: `agent`, `backlog`, `config`
* Make `backlog_grooming` a separate, opt-in Rust workflow. Start with a read-only preview. Only deterministic completion reconciliation qualifies for unattended queue edits. A model can recommend a change, never authorize one.
* Batch verified recommendations on one GitHub issue. Bind each human decision to one exact action and its evidence. A proposal neither claims work nor prevents delivery from claiming it.
* Grooming selects upcoming work. The single-issue planner drafts and critiques splits. Only the deterministic writer may apply an approved plan, after fresh checks. This record enables no runtime behavior or configuration keys.

## Context

Removing `needs-triage` does not insert a row, choose a priority or release a
human assignee. Conversely, an apparently ready row can still be held, depend
on a missing contract, or describe work superseded by a newer ADR. Waiting
for Stage 2 to notice wastes a claim. Guessing the human's intention can put
the wrong work into production.

At `235c4c5`, [BacklogMutation](../../crates/fabrica-core/src/backlog.rs)
already supports closed-row reconciliation, insertion, replacement, reference
substitution and a compound split. It cannot add a first prerequisite by
substitution or reorder rows. The [planning adapter](../../crates/fabrica-agent/src/runner/decomposition.rs)
accepts `proactive_grooming` with `grooming_proposal_bundle`, but the
[delivery command handler](../../crates/fabrica-agent/src/runner/decomposition/commands.rs)
excludes proactive approvals. Neither a trigger variant nor the dashboard's
[workflow label](../../webapp/src/pages/issues/IssueDetailPage.tsx) runs a
queue watcher.

## Decisions

### Bound autonomy by action

In trusted `origin/<default>` `.fabrica/config.yml` version 1, omit `grooming`
or set `grooming.mode: off` by default. `preview` returns a result only to
its caller. `managed` enables the following defaults on the Markdown Issue
backend. `grooming.actions.<action>` may lower authority from `auto_apply`
to `propose_for_approval` to `report_only`, never raise it. Reject unknown
actions, illegal combinations and unsupported backends at preflight. No
fallback from Projects v2 to a second queue. Disabling grooming stops pending
writes, not delivery's existing Stage 1 reconciliation.

| Action          | Managed default and ceiling | Permitted effect                                                                   |
|-----------------|-----------------------------|------------------------------------------------------------------------------------|
| `reconcile`     | `auto_apply`                | Run existing completion cleanup for a verified, inactive completed row.            |
| `diagnose`      | `report_only`               | Show malformed or duplicate rows, cycles, holds and label or dependency conflicts. |
| `insert`        | `propose_for_approval`      | Add one eligible, missing issue at the exact proposed position.                    |
| `prerequisite`  | `propose_for_approval`      | Add a named local blocker to explicit rows, never silently remove an edge.         |
| `reorder`       | `propose_for_approval`      | Apply a human-selected permutation, not a model-selected priority policy.          |
| `duplicate`     | `propose_for_approval`      | Ask which issue to retain. A human redirects references and closes duplicates.     |
| `assignee`      | `propose_for_approval`      | Ask the assignee to confirm intent. Only a human changes assignment.               |
| `split`         | `propose_for_approval`      | Apply the approved decomposition, subject to the separate watch opt-in below.      |
| `intent`        | `report_only`               | Leave triage, ambiguous closure, active work and disputed ownership to humans.     |

`report_only` gives evidence, not a command or a model-generated fix.
Approval of a human-only task records a handoff, not permission to perform
it. Never remove someone else's hold, promote a `needs-triage` issue, resolve product
intent by score, or write through active work. Exclude the Backlog and
grooming issues, PRs and non-local targets. Check live state, labels,
assignees, Backlog `Owner`, linked open PRs and outstanding handoffs for
**every** affected issue, including dependents. Unknown means ineligible.
For insertion require normal Tier 3 issue eligibility apart from table
membership and prerequisite readiness; show any blockers. No claim or
CONWIP exemption follows insertion.

* Reconcile only `CLOSED` with `COMPLETED` or a confirmed legacy null reason, never `DUPLICATE`, `NOT_PLANNED`, inaccessible or missing data. If cleanup would touch active work, leave it to delivery.
* Compare duplicates in both directions: scope and acceptance criteria, inbound references, parentage, dependencies, labels, owners and linked PRs. Prefer preserving referenced work; conflicting evidence is a diagnostic, not a choice by issue age.
* For a possible forgotten assignment, reconstruct who assigned whom and when relative to triage removal. A triager assigned before removal with no later claim is a candidate, not proof. Subsequent assignment, implementation activity, explicit intent or incomplete history rules out a release suggestion.
* Cite the exact producer and consumer requirement for an inferred edge. Show current and proposed neighbors and displaced work for placement. A mention alone establishes neither dependency nor priority.

### Run one bounded unit, then yield

The [ADR 0028](./0028-composable-workflow-topologies.md) pilot takes one
explicit unowned snapshot and returns a validated plan, skip or diagnostic.
No claim, label, comment, checkpoint, child, queue edit or delivery fallback.
Only a later managed invocation may publish or apply.

For managed operation configure one repository writer login and a dedicated
human-designated grooming issue outside the queue. Require both
[ADR 0013](./0013-runner-process-lifecycle-singleton-locking-and-supervision.md)
singleton layers for that login. Keep its renewable runner lease (180 seconds
by default, clamped to 60–900; renewal 60 by default, strictly before half
the effective TTL). Drain the previous writer before rotation. No other
login may take over pending operations automatically. Fence on lease loss.

Use scheduled GitHub Actions or manual dispatch for that identity, not an
LLM on each poll. Preserve Stage 1 precedence: owned work, peer review,
eligible claims, then at most one due grooming unit (scan chunk, candidate
analysis, digest publication or decision application). Failed discovery
is not idle. Reconsider delivery between units; use one foreground session
at a time, never the background Draft lane. Idle-only scheduling may starve.

1. Under single-flight, check due time and the durable repository cursor at `refs/fabrica/state/backlog_grooming`. Create once on confirmed setup, then advance by non-force fast-forward from the observed parent and verify the tip. Store server-time `last_attempt_at` **before** preflight for a due unit, completed source positions, pending unit IDs and receipt pointers. This is progress, not authority. Missing, corrupt or conflicting state stops automation for reconciliation.
2. Require positive operator-set schedule, failure cooldown, page, payload, elapsed-time and spending bounds before automation. Charge pagination, verification, repairs and retries. Enforce cooldown from every failed attempt, including preflight, cancellation, timeout and ambiguous writes. If the attempt cannot be persisted, do no work; back off and suspend automatic dispatch until repaired. Respect GitHub rate-limit delays. No new interval or rate defaults.
3. Compare issue and timeline changes (including labels, assignments and references), Backlog body, decision comments, trusted policy and governing ADR blobs since the last successful scan. Use inclusive time boundaries with stable ID deduplication. Periodically rescan in bounded pages to catch deletions and missed events. Exclude runner bookkeeping from candidate changes. No relevant delta means zero model calls. Prioritize outstanding receipts and human replies over new proposals.
4. Persist pending candidates before advancing past their source page. Advance completion only through fully processed chunks, including explicit skips. Resume interrupted chunks by stable ID; never infer success from telemetry. Recheck live evidence before publication and every effect.

At the cited base the 30 numbered ADRs total 1,209,537 bytes; ADRs 0004,
0011 and 0028 alone total 116,140. Select by subsystem and changed files,
not by stuffing the corpus into a prompt. Omit optional context explicitly;
if required evidence does not fit, stop that item with a diagnostic. Split
digests between whole items, never truncate an approvable plan.

### Verify before asking

For semantic recommendations, including placement, require a second fresh
read-only session from a distinct model family to test the evidence, contrary
signals and exact proposed effect. Reuse [ADR 0003](./0003-stage-prompts-contracts-observability.md)
isolation, untrusted inputs and validated versioned output. Only independent
agreement survives. Disagreement, missing evidence, unavailable verification
or exhausted budget yields no actionable proposal. Deterministic diagnostics
need no model. Split critique is the second opinion for a split.

Pin the trusted default SHA, policy, issue revisions, graph and evidence
references. A different host must reconstruct the inputs from GitHub IDs
and pinned blobs, not the first host's files. Keep unpublished model drafts
within one unit; restart rather than trust a partial result. This is not PR
review. For evidence from a PR use author-owned GitHub state, exact head
and `effective_base_sha` recomputed as its merge base with the trusted
default branch. Any anti-weakening baseline runs from that base checkout,
never the PR tree.

### Decide once on GitHub

Use the designated issue as a rolling inbox, not the Backlog body. Append
one numbered digest per changed batch, no per-issue reminders. The writer
publishes immutable versioned items with evidence links, rationale, exact
before/after, verification outcome, open choices and a copyable command.
Bind the stable item ID to a SHA-256 digest of canonical repository and
inbox IDs, action, targets, evidence versions, policy, plan and choices.
Record the publishing comment ID and digest in the cursor. Display numbers
are not identifiers. Do not publish confidential findings, private references
or their guessable hashes to public comments, refs, logs or telemetry.

Accept one standalone, unedited command per subsequent inbox comment:

```text
/fabrica groom approve <item-id> [d1=opt_b ...]
/fabrica groom decline <item-id>
/fabrica groom defer <item-id>
/fabrica groom resume <item-id>
```

* Read complete paginated history in server creation order with comment ID as tie-breaker. Require the configured trusted publisher, original unchanged payload and matching repository, issue, item, evidence and lineage. Require a non-bot, non-agent `User` with live repository `write`, `maintain` or `admin` permission at decision and application. Never trust association, reactions, edits or quoted examples.
* Apply [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) shared stripping of fenced and indented code, blockquotes and multiline HTML comments. No new HTML marker. Check existing runner markers for trusted identity, entity, hash and lineage. Ignore malformed, unsupported, untrusted or misplaced markers with a redacted `marker.rejected` warning and reason code. Only the authoritative Backlog body supplies delimiters; invalid delimiters are a schema error.
* Persist the first valid transition from pending, keyed by item and command ID. Ignore replays. Only `resume` can reopen a deferral; it requires a new approval. Decline is terminal for unchanged inputs. Before spending credits, check pending, deferred and declined items across runs and hosts by action, target set, material issue evidence and governing ADR content, **not** wording, model, unrelated commits or elapsed time. Changed evidence invalidates old approval and permits fresh evaluation, never automatic approval.
* Before applying, reread the command, item, policy and affected state. Reject conflicting decisions, changed scope or missing history. Persist an applying receipt before effects; on restart read back the result before attempting only missing idempotent steps. Record applied, handed off, stale or failed against the item with actor, command link and affected IDs. Uncertain partial effects require human reconciliation, not a new proposal.

### Serialize only the queue edit

Use [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) and
`refs/fabrica/locks/backlog`. Keep `complete` for `ReconcileComplete`,
`decompose` for compound splits and `groom` for surgical grooming edits.
No model, scan or human wait under this lease.

1. Reread the authoritative body and check live eligibility, approval where required, anchors and exact affected preimages under lock. Reject ambiguous tables, malformed targets, duplicate numbers or incomplete graph evidence. A competing claim wins.
2. `insert_row` verifies one new row at the approved before/after/end anchor. `replace_row` verifies the parent was replaced by the ordered children; use compound `Decompose` for atomic replacement or rescope with downstream rewrites. Keep `update_prerequisites` substitution semantics; extend it with explicit expected-list to desired-list patches for additions, including `None` to the first edge. Verify exact resulting lists, not mere membership.
3. Add `reorder_rows(expected, desired)` for one contiguous unowned interval bounded by unchanged neighbors or table ends. Require the exact old sequence and a duplicate-free permutation of it. Move whole raw row contents, keeping line endings in their slots. Verify the ordered interval, neighbors and unchanged row contents by issue ID. Never sort the whole table to implement a move.
4. Reparse the proposed body before submission. Prove unique issue IDs, valid targets, no self-edge or cycle by three-color DFS and byte-for-byte preservation outside the authorized ranges, including extra columns and prose. Respect [ADR 0019](./0019-native-github-work-graph-and-backlog-backends.md) `table`, `merged` and `native` resolution, including hybrid cycles. Do not simulate native-only dependency changes with table edits. Report unsupported writes; never erase native history.
5. Fence on matching lock SHA and server-clock lifetime immediately before the single body edit (defaults: 60 seconds TTL, 10 remaining, 5 seconds expiry grace). After the settle delay (250 ms default), reread and verify action predicates, including completion cleanup and surviving blockers, not whole-body equality. On conflict rebuild from fresh inputs only while all preconditions still hold, within `locks.max_verify_retries` (default one). Reacquire if needed. Stop on supersession or exhaustion; release only the matching SHA.

### Watch upcoming work without reserving it

Separately opt into `grooming.watch` (default off) with decomposition
`manual` or `auto` and independent critique enabled. Rotate through a bounded
priority window of both Ready and Blocked unowned rows. Compare independent
deliverables, current code boundaries, comparable merged sibling PR size,
churn and review rounds, downstream fan-out and newly accepted or amended
governing ADRs. Missing history is unknown, not evidence of complexity.
Explain the specific mismatch or review risk; do not invent a size threshold.

Pass one snapshot to [ADR 0011](./0011-automated-issue-decomposition.md)
with `proactive_grooming`, `grooming_proposal_bundle` and no synthetic
Stage 2 verdict. Preserve child bounds (2–5 by default, maximum 8), depth
(1, maximum 2), proposal cap (default 2 per issue), draft/critique timeouts
(600/300 seconds), remaining credit limits and critique revisions (default
one, maximum two). Only `approve` after critique qualifies. `already_atomic`,
clarification, rejection or exhaustion cannot cause a split.

Show child stories and acceptance criteria, local DAG, parent disposition,
downstream rewrites and each open decision with options, trade-offs and
recommended default. Bind the item to the exact `proposal_id`. Validate
overrides against its choices; approval accepts displayed defaults for
omitted choices. Both callers must merge trusted parent history with inbox items by
`proposal_id` before publication. Count each proposal once, suppress open
and deferred plans and honor matching issue and ADR hashes on declines.
Honor ADR 0011's explicit human
`needs-decomposition` re-request exception. Never route inbox commands
through delivery's parent-comment handler.

Only after approval, fence the still-unclaimed parent against Tier 3 under
the Backlog lock with a verified `needs-clarification` hold attributed to
the applying receipt. Release the lease before child creation. Reuse
`materialize_decomposition` without another model call, including trusted
child idempotency, lineage and native links. Revalidate downstream rows
under a fresh lease for the compound table edit. Only the proposing writer
resumes. On conflict preserve children, report their IDs and retain the
hold for human resolution. Clear only the writer's own hold after verified
completion. GitHub does not transact issue creation and table edits together.

### Observe without dispatching

Keep `telemetry_schema_version: 1`, `workflow: backlog_grooming` and open
stage IDs such as `scan`, `verify`, `publish`, `apply`, `decomposition` and
`decomposition_critique`. Correlate run, item, issue trace where applicable,
input SHA, counts, duration, usage, decision and redacted failure reason.
Provide an [ADR 0017](./0017-workflow-topology-observability-and-longitudinal-progression.md)
workflow-run descriptor when implemented. Neither it nor telemetry grants
authority, creates delivery claims or extends the seven delivery stages.

## Alternatives considered

* **Repair everything in Stage 1.** Cheap for closed rows, but adds model latency to claiming and makes an inference about intent a write permission.
* **Ask on every issue or edit a single proposal in place.** Simpler rendering, but noisy or liable to change what an earlier approval means. Immutable batches cost a history read.
* **Reserve rows while awaiting review.** Reduces stale proposals but lets an unanswered suggestion block delivery indefinitely.

## Consequences

Humans retain priority and ownership decisions. The price is stale proposals
when delivery wins, limited progress under load and explicit recovery for
cross-resource failures. The lease serializes cooperating writers, not GitHub
UI saves. Read-back detects many conflicts but cannot guarantee isolation
from a simultaneous human edit.

## Follow-up decisions

1. Deliver the ADR 0028 read-only pilot and deterministic hygiene report. Test Ready and Blocked snapshots, opt-outs, incomplete evidence and zero writes on success, cancellation and failure.
2. Add managed admission, cursor, batched decisions and verified completion cleanup. Document operator setup and upgrade, confirm writes and demonstrate a no-op rerun. Test restart, cooldown, permission loss, spoofing, deferral and stale approvals across hosts.
3. Add verified placement, duplicate, assignment and dependency analysis with guarded insert, prerequisite and reorder patches. Exercise hybrid cycles, human edits, simultaneous claims and lost responses.
4. Deliver **proactive sizing and ADR-drift watch as a separate story** after hygiene and approval. Integrate #18's planner and materializer, shared history and hold recovery. Test changed ADRs, critique exhaustion, choice overrides and interrupted child creation. Defer other backends and autonomous destructive actions.
