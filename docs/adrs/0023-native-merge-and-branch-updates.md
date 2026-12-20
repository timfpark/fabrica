---
title: "ADR 0023: GitHub Merge Queue, Pull Request Auto-Merge, and Server-Side Branch Updates"
description: Defines when Fabrica can delegate branch updates and merges to GitHub and how the author resumes convergence or completes delivery after an asynchronous handoff.
author: Tim Park
ms.date: 2026-12-16
ms.topic: concept
subsystems:
  - agent
  - config
  - repo
keywords:
  - adr
  - merge queue
  - auto-merge
  - update-branch
estimated_reading_time: 14
---

## Decision summary

* Status: Accepted (2026-12-16); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (adds explicit merge and branch-update policies, Stage 1 recovery of pending operations, Stage 5c server sync, and asynchronous Stage 6 dispatch and Stage 7 completion).
* Subsystems: `agent`, `config`, `repo`
* Keep `merge.mode: direct` and `merge.update_branch: local` as defaults. Opt into `auto_merge` or `merge_queue` explicitly. Use `update-branch` only for clean required updates with **no configured pre-push gate**.
* Every merge path passes the same live Stage 6a checks, including exact-head human sign-off. Queue CI tests the combined tree; it does not approve the PR.
* A request is not a merge. The author resumes pending operations from GitHub in Stage 1 Tier 1, including closed PRs. Only a confirmed merge enters Stage 6 completion and Stage 7. Never blindly re-enqueue an ejected head.

## Context

[Stage 5](../../crates/fabrica-agent/src/stage5.rs) reconstructs a worktree for convergence, but
[already skips sync](../../crates/fabrica-core/src/convergence.rs) when only the default branch
advanced and GitHub still considers the PR clean. A required update, even without conflicts,
creates a new head and can invalidate CI and reviews. Two agents can each pass CI and still
race at the direct merge or break the default branch when their changes combine.

[Stages 6 and 7](../../crates/fabrica-agent/src/stage6_7.rs) currently run together after a
successful SHA-pinned REST merge. [Tier 1](../../crates/fabrica-agent/src/runner.rs) normally
finds **open** authored PRs. GitHub can merge a queued PR, close its issue and delete the branch
between polls. Neither an open-PR query nor a Backlog row is a durable completion signal.
This record specifies the implementation contract; it does not enable new modes or change CI.

## Decisions

### 1. Separate delivery policy from commit shape

Add two optional fields to version 1 of `.fabrica/config.yml`, loaded from the trusted
default branch. The example shows defaults, not a replacement for `require_human_paths`.

```yaml
version: 1
merge:
  mode: direct          # direct | auto_merge | merge_queue
  update_branch: local  # local | server_first
  strategy: squash      # squash | merge | rebase
  delete_branch: true
```

Reject unknown values. Keep existing paths, strategy, deletion semantics and config
precedence. No automatic mode selection: enabling a repository feature does not opt every
agent into using it. Validate the effective target branch rules, allowed methods, GitHub
API support and actor permissions in preflight and recheck before dispatch:

* `direct` uses the existing REST merge. `auto_merge` requires repository auto-merge and a protected target. Neither is valid on a queue-required target.
* `merge_queue` requires a queue on the resolved default branch, a matching queue merge method, all entries required to pass (`ALLGREEN`) and the CI coverage in decision 7. The queue, not the caller, sets the method. Check actual availability, not a guessed plan based on visibility.
* Keep [ADR 0021](./0021-server-enforced-governance-rulesets-and-scoped-codeowners.md) protection, including scoped CODEOWNERS, stale-review dismissal and no agent bypass. Operators configure rules; the runner never grants itself administration rights. Require same-repository author-controlled heads for delegated writes.

Invalid configuration or a known missing capability fails preflight (`1`). Unknown or
changed capabilities at dispatch stop the write and surface a diagnostic; never silently
downgrade a queue, disable checks or request an admin merge. Upgrade the whole pool before
opting in. Drain pending requests before disabling a feature or retiring an author identity.

### 2. Stage 5c: update only when necessary

After feedback, green head CI and review quorum, pin PR head `H` and target tip `B`.
Keep the three two-second mergeability rechecks (`MAX_MERGEABILITY_RETRIES`); a changed
head restarts convergence. Preserve the existing ancestry fallback for unknown mergeability
and the forced sync after a direct `BaseConflictOrOutOfDate` rejection when `B` is not
an ancestor. Never infer clean mergeability from missing data.

* Clean and eligible: go to 6a without changing `H`. In queue mode let GitHub combine an otherwise eligible behind PR with the base and preceding entries. Do not sync just to chase queue progress. A real conflict or an explicit requirement to update **before admission** still needs 5c.
* Sync required: check `limits.max_sync_attempts` before either implementation. Under `local`, for conflicts, or whenever a pre-push gate applies, fetch and merge `origin/<default>` locally. Invoke `conflict_resolution` only for textual conflicts. Verify ancestry, run `checks.local_command` and all configured validity/anti-weakening checks, then push only on success.
* `server_first` permits a fast path **only** for a confirmed mergeable, behind head, with `checks.local_command: null`, no required local-check evidence and no enabled pre-push verification (including advisory test validity). Otherwise use local sync. A remote commit is already published: running checks afterward cannot satisfy a pre-push obligation. This repository keeps local sync. [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) is not waived; the current [ChecksConfig](../../crates/fabrica-core/src/config.rs) does not yet implement its validity modes.

Defer worktree reconstruction on the fast path until local work is needed. Verify the
same open PR, base, head, ownership and absence of a pending merge. Record intent as in
decision 4 and apply [ADR 0022](./0022-native-pull-request-ergonomics.md) rework Draft
handling before `PUT /repos/{owner}/{repo}/pulls/{pr}/update-branch` with
`expected_head_sha: H` ([REST contract](https://docs.github.com/en/rest/pulls/pulls#update-a-pull-request-branch)).

1. `202` means pending, not success. Return to Tier 1. On a fresh read verify the new head `H'` is the update merge of `H` and the target tip, including `B` in its ancestry. The API does not pin `B`; check actual parents and target history. An unrelated push invalidates the snapshot and is not proof of a sync.
2. On `422` re-read first. A moved head restarts convergence; an already-current branch needs no write. Only a confirmed conflict at unchanged `H` takes the local conflict path. Validation, protection, permission or spam errors are not conflicts. For a timeout or ambiguous response reconcile as pending; never race a local push against an outstanding update.
3. After either verified publication, record the normal author `type=sync` attempt (`from=H`, `head=H'`) once, refresh PR evidence and return to 5b on `H'`. Do not report a skipped local gate as passed. Reapply `needs-review` for missing approvals and follow the configured Draft/Ready lifecycle. No CI result, peer approval or human sign-off transfers from `H`.

### 3. Stage 6a is mandatory before every merge request

Re-read the open PR, linked issue, labels on **both**, base ref, head, reviews and CI
uncached. Require the expected author and default branch, Ready state, no `needs-human`
hold, no blocking review and `review.required_approvals` distinct non-author approvals
on `H`. Require passing [ADR 0020](./0020-native-github-checks-api-and-unified-ci-gating.md)
head CI, including configured commit statuses and excluding `fabrica/*` from the runner's
CI loop. Pending CI goes back to 5b; missing approvals go to review. Auto-merge is not
permission to skip these checks, even with `review.wait_for_ci: false`.

Compute the complete changed-path set against the verified merge base, including both
sides of renames. Never gate on a prompt excerpt or a truncated API file list. A match
in `merge.require_human_paths` **or** `require-human-merge` on either entity requires
the latest decisive review of a non-author, non-agent, non-bot human with live
`write`, `maintain` or `admin` permission to be `APPROVED` with `commit_id == H`.
Dismissed, superseded or stale reviews, label removal alone and queue membership are
not approvals. Missing evidence fails closed.

Without sign-off, **do not merge, enable auto-merge or enqueue**. Publish the existing
human-gate check per policy and use the Stage 6a handoff: explain the gate, remove
`needs-review`, set `needs-human` on PR and issue, route to the human owner, clear
Backlog ownership with `Ready for human merge: PR #<pr>`, clean up and return to
Stage 1. Workflow changes (`.github/workflows/**`) and missing workflow permission
still require manual merge even after approval. On resumption run 6a again.

### 4. Stage 6b dispatch and durable handoff

Use the [GitHub pull request mutations](https://docs.github.com/en/graphql/reference/pulls)
on the PR node ID. Revalidate 6a immediately before the write; discard stale decisions.

* `direct`: `PUT /repos/{owner}/{repo}/pulls/{pr}/merge` with `sha: H` and `merge_method: strategy`. Keep the two per-head race retries (`MAX_STAGE6_MERGE_RACE_RETRIES`) through Stage 5 on recoverable `405`/`409`; a moved head requires fresh convergence.
* `auto_merge`: if already immediately mergeable, use the same pinned direct path by design. [GitHub offers auto-merge only while requirements remain](https://docs.github.com/en/pull-requests/how-tos/merge-and-close-pull-requests/automatically-merging-a-pull-request). For a verified remaining server-side wait such as a required deployment, use `enablePullRequestAutoMerge(pullRequestId, expectedHeadOid: H, mergeMethod)` with the uppercase strategy. Do not include a stack. Unknown blockers or a mutation error never authorize a REST fallback.
* `merge_queue`: `enqueuePullRequest(pullRequestId, expectedHeadOid: H, jump: false)`. Respect queue order. Neither enable auto-merge as a second request nor call direct merge on rejection.

For asynchronous operations, the PR author under the [ADR 0013](./0013-runner-process-lifecycle-singleton-locking-and-supervision.md)
singleton owns recovery. Before dispatch, add and verify a `fabrica:pending` PR label
and an author-owned top-level PR comment recording intent. The label is a discovery
index, never authority. Use existing `fabrica:idempotency` v1 keys
`delivery:<pr>:<issue>:<H>:<B>:<operation>:<phase>` with decimal numbers, full 40-hex
SHAs, operation `update`, `auto_merge` or `merge_queue` and phase `intent`, `accepted`,
`retired`, `followup` or `done`. Use GitHub comment creation times and IDs for ordering.
Write one standalone marker per checkpoint within the 1,024-byte limit; never truncate.
Record the observed queue entry ID and candidate group SHA when available as diagnostic
context; verify against GitHub before use. No new attempt type or local state file.

Apply [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md)
to all markers here. Use the shared parser excluding fenced/indented code, blockquotes
and multi-line HTML comments. Verify Tier 1 runner trust, actual PR author, exact
repository, surface, entity, issue linkage via the verified PR-body trace, operation
key and SHA lineage. Require author comments for sync/CI attempts; validate PR-body
evidence against the independently computed base and head. Ignore malformed, forged
or out-of-scope markers with a redacted `marker.rejected` warning and reason code.
Invalid authoritative Backlog delimiters remain schema errors. A label without trusted
intent cannot authorize a write.

On acceptance record `accepted`, release the disposable worktree/local branch and
return to Stage 1. Retain ownership and CONWIP occupancy, remote branch and Backlog
row. No completion events, issue closure or follow-ups yet. A definitive rejection
retires the intent: use decision 2 for an update, restart convergence on a stale
head and escalate other merge rejections. A lost response, partial
GraphQL result or crash after intent means **observe first**, not retry. Reconcile
even if the mode changes. Never treat `clientMutationId` as a deduplication guarantee.

### 5. Stage 1 Tier 1: reconcile before resuming owned work

Before resuming an issue without an open PR, page through the author's pending PRs
in **all** states, independent of the Backlog and `needs-review`. Also check for native
requests on open authored PRs before Stage 5. Use the normal poll and rate-limit
budget; rotate unfinished pages fairly. A waiting entry does not monopolize a cycle.
Recover missing indexes from trusted intent on discovered PRs. Do not start duplicate
implementation while ownership or operation state is uncertain.

For an open PR with an `update` intent, resume decision 2, not merge polling. Wait
while `H` is unchanged. Retire the intent and remove the label after accounting
for the verified sync or confirming that no update was applied. Never publish a
second update when the first one's outcome is unknown. For merge requests:

1. **Merged:** verify `merged`, `mergedAt`, target, PR head and merge commit identity with GitHub, even if the first observation follows a lost response. Continue at decision 6. A mismatch requires human reconciliation, not credit for another head.
2. **Closed unmerged:** retire the request and escalate the unresolved issue; never infer delivery from a missing branch, missing queue entry or closed issue. Independent human issue closure retains ordinary closed-row semantics.
3. **Open and active:** check `autoMergeRequest` or `mergeQueueEntry` and the corresponding actor and timeline. Leave a matching request alone. Freeze author pushes. If the head, target, governing policy, labels, reviews or checks invalidate eligibility, withdraw the author's request with `disablePullRequestAutoMerge` or `dequeuePullRequest` and confirm absence before rework or handoff. Never adopt or cancel another actor's request. Re-read after cancellation races; an already merged PR takes precedence. Escalate unverified cancellation immediately.
4. **Open and absent:** distinguish a confirmed removal from an incomplete read using the timeline. A human dequeue or disabled auto-merge is a stop, not permission to undo the human action. For a verified new head return to Stage 5 after the prior request is inactive. For a GitHub ejection use the procedure below. Unexplained disappearance, contradictory state or ambiguous dispatch never triggers a second submission.

Use the server timestamp of intent for the existing `polling.ci_timeout_seconds`
deadline (default 1,800 seconds), not process uptime. On expiry withdraw active merge
requests, verify and escalate; an unresolved update requires human inspection, not
a second PUT. Record attempted actions before writes, including failed attempts;
reconcile transient failures no sooner than `polling.interval_seconds` (default 60)
and honor longer GitHub backoffs. If recording fails, do not dispatch. On terminal
failure use ADR 0002 human escalation, not an unbounded polling loop.

`expectedHeadOid` guards submission, not future writes. GitHub does not atomically
bind labels to a pending merge, and a writer's push need not disable auto-merge.
Server protections remain essential. To impose a new hold after dispatch, cancel
and verify removal **before** editing labels or pushing. Polling alone cannot make a
late label a veto. Repositories requiring that guarantee must not delegate merges.

#### Queue ejection and retry accounting

Correlate `AddedToMergeQueueEvent` and `RemovedFromMergeQueueEvent` by PR, queue,
actor and submission window. The removal reason is a hint. For CI failures verify
the candidate against the queue entry, exact group commit, base and membership. Fetch checks on
the **group SHA**, then the matching `merge_group` Actions run, attempt, failed jobs
and redacted log tails. A branch-name prefix, nearest timestamp or green PR head
alone cannot establish attribution. If a group vanished between polls and cannot
be reconstructed, escalate rather than guessing.

* Confirmed base conflict or required update: return to 5c against the current target. A sync consumes one normal `limits.max_sync_attempts` slot (default 3).
* Reproducible regression attributable to this PR against the group's base: feed the pinned failure evidence to 5b `ci_fix` on the **PR branch**, never the temporary group ref. A published fix consumes one `limits.max_ci_fix_attempts` slot (default 2).
* Compare like checks on the base first. For `inherited_from_main`, wait for recovery within the deadline; for `infra_flake`, use only a still-valid rerunnable run within `limits.max_ci_infra_reruns` (default 2, checked via `run_attempt`). Neither consumes a code-fix slot. A rerun cannot resurrect an ejected group. For ambiguous multi-PR interactions, expired runs, `unknown` or no safe corrective change, escalate with run links.

Deduplicate observations by removal event ID. Retire the intent before rework and
remove the pending index only once the next state is durable. Require a **new verified
head**, fresh CI, reviews and 6a before automatic re-entry. Count existing author
`sync` and `ci_fix` attempts by distinct resulting SHA per type after the latest
authorized human `needs-human` removal, across restarts. Check `count >= limit`
before work; exhaustion or unverifiable accounting escalates. No same-head retry
loop, synthetic attempt on polling, or reset on dequeue.

### 6. Confirmed merge: finish once, including after restart

Use the existing synchronous completion sequence for a recovered merge, adding
the following checkpoints for delegated requests. The author reconstructs the PR
diff, reviews, comments and issue from GitHub without the original worktree.
Use `(repo, PR, merge commit)` as the completion identity.

1. Emit `pr.merged` at GitHub's merge time with the original `issue_trace_id`, head and actual merge SHA, never assuming the synthetic group SHA landed. If `merge.delete_branch`, delete only the unchanged, owned remote branch; already absent is success. Never delete a reused branch.
2. Confirm the linked issue closed via `Closes`; explicitly close if still open after verifying linkage and no intervening reopen. Require `CLOSED` with `COMPLETED` or legacy `null`. Escalate conflicting dispositions. Apply `BacklogMutation::Complete` via the configured backend. For Markdown, re-read under `refs/fabrica/locks/backlog`, fence ownership and TTL, remove the row and satisfied prerequisite references, verify and release per [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md). Promote unowned blocked rows only when all prerequisites are satisfied; preserve native edges per [ADR 0019](./0019-native-github-work-graph-and-backlog-backends.md).
3. The existing Tier 3 `ReconcileComplete` pass (up to three rows per cycle) may win the race or repair a failed edit. Verify the desired state and accept a no-op. Keep the existing diagnostic fallback on contention. This pass never invokes Stage 7 or consumes the PR checkpoint.
4. Persist `followup` before launching Stage 7 in a fresh detached read-only worktree. File warranted `needs-triage` issues under existing routing and credit limits. Always clean up. On a failed session, unavailable diff or interrupted `followup` without `done`, report `completed_followup_skipped` and identify any partial filings for human review rather than replaying a non-idempotent session.
5. Emit `issue.completed` after that terminal outcome, with actual timings and retry counts. Persist `done` before removing the label. On replay only finish outstanding cleanup. Reuse a stable UUID per completion identity and event name for idempotent ingestion across the emit/checkpoint crash window. Delivery remains best effort, not a transaction with GitHub.

The optional [telemetry reconciler](./0007-telemetry-database-state-ledger-and-outbox.md)
remains read-only. Its synthetic milestones for manual merges neither trigger nor
suppress runner work. No webhook, dashboard change or central database is required.

### 7. CI and rollout

Before requiring a queue, extend [CI](../../.github/workflows/ci.yml) and **every**
downstream required Actions workflow alongside existing PR and push triggers:

```yaml
on:
  pull_request:
    branches: [main]
  push:
    branches: [main]
  merge_group:
    types: [checks_requested]
```

Use the actual target branch downstream. Check out the event SHA
(`github.event.merge_group.head_sha` for groups), keep required job names and
dependencies, and isolate concurrency by group ref or SHA. Never cancel unrelated
groups, depend on `pull_request` fields in group jobs or skip required contexts via
PR-only filters. External CI must handle `gh-readonly-queue/` refs and report on
the group SHA. Do not require PR-only `fabrica/*` contexts on groups without an
independent producer that verifies every member; never copy green checks to the group.
If required coverage cannot be provided, do not enable the queue.

Keep gate inputs separate from bounded model context. The five default-branch
changes ending at `dbced14` span 39 files and 224,325 diff bytes, more than the
65,536-byte `pr_diff_bytes` default. Page authoritative reads to completion or fail
closed. Use [ADR 0003](./0003-stage-prompts-contracts-observability.md) truncation
for prompts, including tail-preserving `ci_logs_bytes` (49,152 by default). Peers
read author-published PR validation evidence from GitHub and independently derive
`effective_base_sha = merge-base(B, H)`. Run anti-weakening baselines on a checkout
of that SHA on the author host or CI, not on the PR branch or a Stage 4 host.

Dry-run the [queue configuration](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue)
on a protected test branch. Verify combined-tree failure and ejection, stale human
approval after an update, and recovery after a merge between polls with the branch
and Backlog row already gone. Roll out CI first, then align rules and mode while
agents are paused. Roll back by draining or cancelling requests before reverting rules.

## Alternatives considered

* **Infer mode from repository settings.** Availability does not express operator intent or prove that all required checks run on groups.
* **Always update remotely, falling back on every `422`.** This publishes before configured checks and mistakes stale-head or validation failures for conflicts.
* **Wait in Stage 6 or finish from closed rows alone.** Blocking consumes an agent slot; a closed row cannot prove a merge or recover Stage 7 after another agent removes it.
* **Re-enqueue unchanged heads on failure.** Repeated group failures could evade SHA-deduplicated retry limits and repeatedly invalidate other agents' CI.

## Consequences

Queue adopters trade extra combined-tree CI and possible queue latency for testing
the actual integration order. Auto-merge saves only the remaining server-side wait;
it does not serialize competing PRs. The default path needs no new repository
feature. Delegation adds durable PR bookkeeping, requires the author identity to
resume, and deliberately favors human intervention over duplicate submissions,
unverified completion or duplicate follow-up issues.
