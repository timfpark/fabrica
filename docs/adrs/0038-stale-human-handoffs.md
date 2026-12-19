---
title: "ADR 0038: Stale Human Merge Handoffs"
description: Detect lost merge readiness without giving an observer authority to release a hold or repair a branch
ms.date: 2026-12-19
ms.topic: concept
subsystems:
  - agent
  - backlog
  - observability
---

## Decision summary

* Status: Accepted (2026-12-19); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (foreground handoff observation and repair), amends [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) (conditional unowned outcome update), amends [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) (paired receipt purposes) and amends [ADR 0030](./0030-paired-hold-release.md) (manual-only observation, never release).
* Subsystems: `agent`, `backlog`, `observability`
* The foreground author may report a confirmed conflict or required update without changing either hold. Only normal authorized release returns an eligible PR to Stage 5.

## Decision

An open PR can lose mergeability after CI, review and handoff. Neither an older base nor a `needs-human` label proves that happened. Do not put held work into the Draft promotion worker or poll every held PR on each wakeup.

For direct merges with the Issue backlog, rotate by PR number over the existing Stage 1 open list. Attempt one held author PR per minute at most, recording the attempt before I/O even on failures. This is a per-process limit, not a timer during foreground work. On the single-page clean path a detail read costs one REST and one GraphQL request plus one backlog read (at most 180 additional requests/hour). Unknown results skip the backlog read. Only candidate changes need complete histories, comments and write fences. Use existing GitHub pagination limits (default 50 pages per collection), never partial evidence. Defer errors to another turn and report `pr.handoff_check` with action, available head/base correlation and redacted errors.

Require an open, non-Draft, non-fork PR targeting the default branch with a unique local closing link. Both open entities must retain the author's exact `needs-human` applications, without clarification or queued review. Require one Tier 1 `paired-hold` PR comment matching both native event IDs and the current PR, issue and head. Keep the shared 1,024-byte Form A grammar, Markdown stripping (including code, quotes and multiline comments), pool and actor checks and `marker.rejected` reporting. The canonical summary now appends `Stage 6 human merge handoff.` or `Stage 6 manual merge only; no paired release.` The latter never qualifies for issue release, including on older runners that require the original summary. For a legacy receipt require the immediately preceding author comment to identify the same Stage 6 PR, issue and head after prior releases and no later than PR labeling. Do not infer a handoff from an ordinary escalation or from prose alone.

Use uncached GitHub PR data. Require `false` with `dirty`/`conflicting` or `true` with `behind`, not missing, contradictory or unknown values. Confirm the same head, base SHA, link, holds, receipt and result before writing. Under the existing `outcome` lease compare and swap only the matching unowned row between `Ready for human merge: PR #N` and `Human merge blocked: PR #N needs base sync`. Recheck evidence on each attempt before the final ownership and TTL fence; use one PATCH per fence and verify the result. Restore readiness only with a current receipt, positive mergeability without a required update, exact-head quorum and passing Stage 6 CI. Ready still means **awaiting human action**.

After correction, announce the block once per PR, head and label pair. Check the author's top-level comment title on GitHub before a single POST, including after restart or a lost response. Later base movement alone does not notify again. A crash between writes leaves a blocked row eligible for notification. GitHub offers no transaction across timelines, PRs, comments and the backlog; uncertainty defers writes rather than granting authority.

## Repair

Use [operator release](../operations.md#repairing-a-stale-human-handoff), not approval of the obsolete head. Keep ADR 0030's permission, event, linkage and deletion fences, the normal retry window, Stage 5c local verification and review queue. No new branch-update service, review dismissal or hold override is needed. Re-evaluate paths, labels, CI and reviews on the replacement head. The author's prior Stage 6 summary can only tighten the gate, retaining human or manual-only merge even if a path disappears in repair. A human release is never a review.
