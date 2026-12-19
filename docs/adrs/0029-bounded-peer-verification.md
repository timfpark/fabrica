---
title: "ADR 0029: Bounded Peer Verification Prompts"
description: Preserve complete substitute review evidence under a hard prompt ceiling and hold unrenderable reviews without repeated attempts
ms.date: 2026-12-18
ms.topic: concept
subsystems:
  - agent
  - config
---

## Decision summary

* Status: Accepted (2026-12-18); amends [ADR 0003](./0003-stage-prompts-contracts-observability.md) (Stage 4 input budgets and preflight failures), amends [ADR 0025](./0025-peer-finding-verification.md) (full diff allowance) and amends [ADR 0027](./0027-trusted-peer-re-review.md) (substitute review input and recovery).
* Subsystems: `agent`, `config`
* Only Stage 4 with required verification targets can use twice `pr_diff_bytes`. Keep the combined history and target limit and the hard total prompt limit. Never filter or clip verification evidence.
* On deterministic input refusal, pause the current PR and linked issue instead of spending model retries. Rebuild the evidence on requeue.

## Decision

The roughly 95 KB diff on #1212 exceeded the ordinary 65,536-byte allowance.
Repeating the same render could not help. Recent default-branch diffs measured
25,943 and 552,347 bytes (`fc13cbb` and `be4b8b3` against their parents).
Doubling the allowance covers the incident without admitting the larger change
or increasing the cost ceiling for every review.

The substitute still reconstructs the inventory from GitHub and computes the
diff from the unique merge base of the trusted base branch and detached PR head.
No author-local files, extra model pass or new transport are required.
Use the built-in template with trusted appendices only. Count UTF-8 bytes:

* Allow up to `2 × pr_diff_bytes` (131,072 by default) for the raw unified diff, including lockfile and binary sections.
* Require all framed, escaped targets and review history together to fit `comments_bytes` (49,152).
* After repacking lower-priority context, require the entire prompt, including framing, appendices and immutable envelope, to fit `total_prompt_bytes` (196,608).

Reject missing, ambiguous or over-limit evidence before invoking the model.
Recheck the head, queue and claim before applying the existing human holds.
Report the failing input and, for overflow, required and allowed bytes.
Do not record a model failure, submit a partial review or dismiss anything.
The hold works across hosts without a new marker or a cache keyed only by SHA.
It requires [operator requeue](../operations.md#recovering-a-paused-peer-verification)
even after a policy change. Transport failures, model retries, first reviews,
verification validation and dismissal authority are unchanged.
