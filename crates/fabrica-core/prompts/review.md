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
* **Re-reviews:** When prior review threads are present below, scope your review to verifying prior fixes/dispositions and checking for newly introduced regressions. Do not repeat already-addressed points, contradict earlier rounds, or introduce unrelated optional nits.
* Pin each finding to exact `path`, `line`, optional `end_line`, and `side` (`RIGHT` or `LEFT`, defaulting to `RIGHT`).
* Keep `comment` and optional `suggestion` as prose. Do not write GitHub suggestion fences or Fabrica markers; the runner adds them after validation.
* Use optional `suggested_code` only for a small, unambiguous mechanical fix (such as a typo, lint, missing import, or simple guard) within one `RIGHT` diff hunk. Otherwise omit it or use `null`.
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

{{issue_title}}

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
