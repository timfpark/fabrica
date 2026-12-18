---
title: "ADR 0025: Independent Verification of Prior Blocking Findings"
description: Bind Stage 4 substitute review evidence to complete GitHub discussions, individual objections and the exact PR head
ms.date: 2026-12-17
ms.topic: concept
subsystems:
  - agent
  - repo
---

## Decision summary

* Status: Accepted (2026-12-17); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (Stage 4 re-review), amends [ADR 0003](./0003-stage-prompts-contracts-observability.md) (conditional review input and output), and amends [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) (explicit pool trust for substitute verification); amended 2026-12-17 by [ADR 0027](./0027-trusted-peer-re-review.md); amended 2026-12-18 by [ADR 0029](./0029-bounded-peer-verification.md).
* Subsystems: `agent`, `repo`
* An independent Stage 4 peer must explain each active objection from another trusted pool reviewer against the exact PR head. Neither a resolved thread, a feedback disposition, an applied suggestion nor an approval count proves a fix.
* Publish the evidence in the commit-pinned review. Verification alone leaves the original request active. [ADR 0027](./0027-trusted-peer-re-review.md) governs routing and targeted dismissal by the same substitute.

## Context

In #968, the author applied a suggestion in `52d499b1`. A different reviewer
could check that malformed backlog Markdown now produces no candidates while
valid rows still reach discovery. A generic approval would not show that the
reviewer inspected that behavior. Stage 5a also resolves threads when declining
or deferring feedback, so filtering to open threads would lose objections.

## Decision

Use the latest decisive non-author review per login (`submitted_at`, then
numeric ID). `COMMENTED` does not supersede `CHANGES_REQUESTED`; `APPROVED`
and `DISMISSED` do. Select every active change request from a different
explicitly allowlisted peer. Require the authenticated substitute to be
allowlisted too and distinct from the PR author. A bot suffix, association or
write access alone does not confer that trust. First reviews, reviews of one's
own requests and unrelated human reviews do not require substitution evidence.
No new GitHub marker, permission or author-side declaration is introduced.

### Cross-host inputs

Read GitHub, never another runner's session. Join uncached paginated REST PR
reviews and review comments to GraphQL review threads by comment node ID.
Use the native numeric `pull_request_review_id`, author and original commit,
not timing or path similarity. Compare the complete comment inventories,
paths, bodies and reply links. Include resolved and outdated threads and all
replies, previous review bodies and existing ADR 0016 verified author feedback
summaries as untrusted context. Source claims are not evidence.

For each selected review require a prior full SHA different from the current
head and at least one attributable inline or folded blocking finding. Assign
`comment:<REST ID>` to each original `**[blocking]**` inline finding. Assign
`body:<one-based line>` in the trimmed review body to each folded blocker
under `## Findings`, using its opening bullet's line. Indented continuations,
suggestions and fenced blocks belong to that item, even when the comment
starts with a fence on the next line. Skip the heading and entire non-blocking
items. Reject empty comments and unclosed fences in folded findings.
Each other nonblank line remains a separate target even when inline findings
exist, since top-level prose can carry additional objections. This can require
explaining a summary as well as its details. Reject unsupported or ambiguous
inventories rather than infer blockers from prose alone.

The reviewer uses the read-only detached current head and the existing
three-context-line PR diff. Its effective base is the unique merge base of
`origin/<base_branch>` and the reviewed SHA, not the author's workspace.
There is no new anti-weakening run or execution of PR code.

### Prompt and evidence

The built-in template and appendices receive untrusted `review_targets`,
`review_threads` and `pr_diff`. Reject replace mode for substitution. Keep
the existing 49,152-byte comment budget for the combined targets and threads,
65,536-byte diff and 196,608-byte total defaults. The #968 merged diff measured
53,463 bytes and its fix alone 935 bytes. Never clip these verification inputs:
reject missing, filtered or oversized evidence, including replies beyond the
GraphQL window of 50 detected by the REST inventory. REST uses 100 items per
page with the existing bounded pagination policy. Read failures abort rather
than turning an unknown history into a first review.

Schema version 1 adds `verification` only when targets exist. For example,
one `items` entry for an inline objection might look like this:

```json
{
  "repo": "example/project",
  "pr_number": 42,
  "head_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "items": [
    {
      "review_id": 701,
      "finding_id": "comment:901",
      "outcome": "addressed",
      "path": "agent_adapter.rs",
      "side": "RIGHT",
      "line": 870,
      "explanation": "The parse failure now returns an empty list instead of aborting discovery.",
      "regression_check": "Valid documents still reach the valid rows iterator.",
      "blocking_finding_index": null
    }
  ]
}
```

Require exact repository, PR, SHA and set equality on `(review_id, finding_id)`
without duplicates. Each item cites a `LEFT` or `RIGHT` line in the supplied
diff, gives a distinct explanation and reports a regression check (at least
five words each). The runner validates structure and locations, not the truth
of prose. An `unresolved` item requires `request_changes` and a zero-based
index into `findings` pointing to a blocker covering that location. An
`addressed` item must not reference a blocker. New regressions still block.

Missing evidence, invalid outputs and format-only repairs cannot authorize
substitution. Use the bounded Stage 4 failure path. Before each submission,
including a folded 422 retry, compare fresh GitHub history and feedback, check
the live PR, claim, CI and exact head, and discard stale results. The Reviews
API pins `commit_id` but cannot atomically freeze discussions. Render sanitized,
redacted evidence in the review body for inspection, not as reusable authority.

## Alternatives and trade-offs

Counting an unrelated approval or trusting the author's closure is cheaper but
cannot establish coverage. Requiring the original reviewer alone prevents
independent checks. Native GitHub state adds reads and conservative rejection
of incomplete legacy reviews, but avoids a new marker protocol or shared disk.
See ADR 0027 for the subsequent decision on claim routing and dismissal.
