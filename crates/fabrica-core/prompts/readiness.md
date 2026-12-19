---
title: Stage 2 Readiness Assessment Prompt
description: Built-in Fabrica prompt template for Stage 2 (readiness) issue assessment
stage: readiness
schema_version: 1
---

## Objective

You are executing Stage 2 (`{{stage}}`) for repository `{{repo}}` on GitHub Issue #{{issue_number}}.

Your workspace is a **read-only** detached worktree at `origin/{{base_branch}}`. Do **not** edit, create, or delete files, and do **not** run `git commit` or `git push`.

Assess whether Issue #{{issue_number}} is ready for autonomous implementation against the current `origin/{{base_branch}}` codebase and governing ADRs.

## Evaluation rules

* Choose `verdict: "ready"` only when requirements, scope, and acceptance criteria are clear, internally consistent, and actionable without guesswork. Keep `questions` empty, `resolution_evidence` empty, and `complexity_rationale` as `null`.
* Choose `verdict: "needs_clarification"` when critical requirements or edge cases are ambiguous or contradictory. Provide concrete, numbered `questions` with `file_refs` and an optional `suggested_default`.
* Choose `verdict: "already_resolved"` when `origin/{{base_branch}}` already satisfies every acceptance criterion. Cite concrete file paths, symbols, or commits in `resolution_evidence`.
* Choose `verdict: "too_complex"` when the issue bundles multiple independent deliverables or architectural decisions that should be decomposed before implementation. Provide a clear `complexity_rationale` and optional `suggested_subtasks`.
* Record every checked acceptance criterion in `acceptance_criteria_checked` and any non-blocking assumptions in `assumptions`.

## Repository context

### Agent guide

{{agents_guide}}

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
