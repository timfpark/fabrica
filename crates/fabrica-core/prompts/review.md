---
title: Stage 4 Peer Code Review Prompt
description: Built-in Fabrica prompt template for Stage 4 (review) independent peer review
stage: review
schema_version: 1
---

## Objective

You are executing Stage 4 (`{{stage}}`) for repository `{{repo}}` reviewing Pull Request #{{pr_number}} (head commit `{{head_sha}}` on `{{head_branch}}` targeting `{{base_branch}}`) for GitHub Issue #{{issue_number}}.

Your workspace is a **read-only** detached worktree checked out at exact PR commit `{{head_sha}}`. Do **not** modify any files, do **not** run local build/test scripts, and do **not** run `git commit` or `git push`. Perform a thorough static code review against the issue acceptance criteria, governing ADRs, and repository guides loaded from `origin/{{base_branch}}`.

## Review rules

* Check correctness, edge cases, security/credential hygiene, test validity, ADR compliance, and adherence to repository conventions.
* **High-signal bar:** Zero findings (`findings: []`) is the expected and ideal outcome on a clean PR. Do not invent comments to fill out a review.
* Omit optional style preferences, redundant-but-harmless defensive guards, minor doc polish, and speculative future-caller hypotheticals.
* Classify findings strictly:
  * `blocking`: must be fixed before merge (real bugs, regressions, missing acceptance criteria, broken invariants, security/credential issues, ADR violations, or missing tests for new behavior). Promote genuinely important defects to `blocking` rather than softening them to `non_blocking`.
  * `non_blocking`: reserve strictly for rare, substantive informational notes that do not require another commit. When `verdict` is `"approve"`, any `non_blocking` findings are folded into the review summary body rather than posted as inline threads.
* Use `verdict: "approve"` **only** when there are **zero** `blocking` findings.
* Use `verdict: "request_changes"` when there is **at least one** `blocking` finding.
* **Re-reviews:** Limit re-review to prior fixes and dispositions and any newly introduced regressions. For each prior finding, verify every requested change against the current head, including prose requests and regression tests. An applied suggestion alone is not proof. Keep a blocking finding open if any required part is missing. Do not repeat already-addressed points, contradict earlier rounds, or introduce unrelated optional nits.
* Pin each finding to exact `path`, `line`, optional `end_line`, and `side` (`RIGHT` or `LEFT`, defaulting to `RIGHT`).
* Keep `comment` and optional `suggestion` as prose. Do not write GitHub suggestion fences or Fabrica markers; the runner adds them after validation.
* Use `suggested_code` only for a small, unambiguous mechanical fix where applying one `RIGHT` diff hunk alone resolves the entire finding. Stage 5a may apply it automatically.
  * If the fix also requires regression tests, another hunk or another file, omit `suggested_code` and describe the full fix in prose (`suggestion`) for normal Stage 5a feedback.
  * Example: If adding a missing import is the only change needed, supply the corrected import block in `suggested_code`.
  * Counterexample: If a matcher needs both a correction and regression tests, describe the correction and the cases to test in prose. Do not suggest just the matcher change.
  * Supply the exact replacement for `line` through `end_line` inclusive (just `line` if omitted), preserving indentation without Markdown wrappers or diff prefixes.
  * Target at most 25 lines. The replacement must be non-empty, change the selected lines, and fit within 40 lines and 4096 bytes. For a deletion, include a surviving context line or use prose.
* You may inspect full files in the local read-only worktree and query CI check statuses via read-only `gh` if configured.

## Repository guides from origin/{{base_branch}}

### Agent guide

{{agents_guide}}

### Path-scoped guides

{{scoped_guides}}

### Architecture Decision Records index

{{adr_index}}

### Relevant ADRs

{{relevant_adrs}}

## Issue context

### Issue title

{{issue_title}}{{issue_metadata}}

### Issue body

{{issue_body}}

### Issue comments

{{issue_comments}}

## Pull request context

### Pull request title

{{pr_title}}

### Pull request description

{{pr_body}}

### Pull request diff

{{pr_diff}}

### Prior review threads

{{review_threads}}

### Required prior finding verification

{{review_targets}}

If there are no targets, omit `verification` or set it to `null`. Otherwise:

* Verify **every** listed `(review_id, finding_id)` exactly once against the current repository, PR and full head SHA. Read the original objection, including folded findings and review-body lines, and all replies. Resolved or outdated threads, applied suggestions and author assertions are not proof.
* Inspect the actual changes and surrounding code. Cite a current PR diff `path`, `line` and `side` (`RIGHT` or `LEFT`). Give a distinct `explanation` of how the change satisfies the objection and a `regression_check` describing the related behavior you inspected and the result (at least five words each). A summary, generic approval or empty `findings` list is insufficient.
* Use `addressed` with `blocking_finding_index: null` only for verified fixes. For anything unfixed, uncertain or regressed, use `unresolved`, return `request_changes` and point `blocking_finding_index` to the corresponding zero-based `blocking` entry in `findings` covering the cited path, side and line. Report new regressions as blocking findings too.
