---
title: "ADR 0030: Paired Hold Release"
description: Bind a human PR release to the exact needs-human label applications on the PR and its linked issue
ms.date: 2026-12-18
ms.topic: concept
subsystems:
  - agent
---

## Decision summary

* Status: Accepted (2026-12-18); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (paired escalation and Tier 1c discovery), amends [ADR 0003](./0003-stage-prompts-contracts-observability.md) (human reset and recovery telemetry) and amends [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) (Tier 1 paired hold receipt); amended 2026-12-19 by [ADR 0038](./0038-stale-human-handoffs.md).
* Subsystems: `agent`
* Only the foreground PR author may remove the matching issue `needs-human` after an authorized PR release. The removal is neither approval nor permission to merge.
* Require native label event IDs and one matching trusted PR receipt. Missing or ambiguous evidence requires [operator recovery](../operations.md#releasing-a-paired-hold).

## Decision

Removing a PR label resets retries but leaves a paired issue pause blocking discovery. Label absence, similar timestamps and the same actor cannot distinguish a pre-existing or reapplied pause. GitHub does not group the two writes into one operation.

For a Stage 4 or 5 escalation or an automation-eligible Stage 6 handoff, compare both uncached timelines before and after labeling. Only one new application by this runner on each entity qualifies. Post a dedicated top-level PR comment containing this Form A marker:

```text
<!-- fabrica:paired-hold v=1 pr=95 issue=12 head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa pr_event=9500 issue_event=1200 -->
```

Use the shared ADR 0016 formatter and Markdown parser, including the 1,024-byte line limit and exclusion of fenced or indented code, quotations and multiline comments. Require the canonical comment from the authoring runner or an explicitly trusted peer who applied both labels. Reconstruct its fields from the live PR, issue and event IDs. Reject malformed, untrusted and out-of-scope markers with `marker.rejected`. A failed receipt must not prevent escalation. Manual-only merges get no release receipt; [ADR 0038](./0038-stale-human-handoffs.md) permits observation only.

Before queue handling or convergence, require an open authored non-fork PR targeting the default branch, one unambiguous local closing link and an open held issue other than the backlog. Use native closing references when available, otherwise local closing keywords. Branch alone is insufficient. Another open PR linked to the issue blocks release.

The latest PR label transitions must be the recorded application followed by removal by a non-author, non-bot human outside the pool with live write, maintain or admin permission. The issue's current application must be the recorded event. The receipt must follow both applications (same second allowed) and strictly precede removal. Do not substitute an older authorized reset for the latest transition.

Recheck live eligibility, head, linkage, labels and both complete histories before deleting the single issue label. GitHub has no atomic compare-and-delete by event ID. Use one DELETE attempt, confirm the resulting state and start from fresh evidence on later polls, never blindly replay a timed-out write. Paginated reads use the existing API safety limit; errors and truncation fail closed. Report `issue.paired_hold` with `released`, `held` or `not_recorded` and a redacted reason for failures.

The receipt travels through GitHub across restarts and hosts. No assignment, backlog, review or approval changes are part of release. Normal CI, review, exact-head human approval, reserved paths and manual-merge rules remain in force.
