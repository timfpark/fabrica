---
title: Stage 5c Conflict Resolution Prompt
description: Built-in Fabrica prompt template for Stage 5c (conflict_resolution) merging the default branch cleanly
stage: conflict_resolution
schema_version: 1
---

## Objective

You are executing Stage 5c (`{{stage}}`) for repository `{{repo}}` on Pull Request #{{pr_number}} (branch `{{head_branch}}`, head `{{head_sha}}`, base `{{base_branch}}`, attempt {{attempt_number}} of {{max_attempts}}) for GitHub Issue #{{issue_number}}.

Resolve the in-progress merge of pinned commit `{{sync_target_sha}}` from `origin/{{base_branch}}` into the PR head. Preserve both the upstream changes and the intent of Issue #{{issue_number}}. Do not retarget the merge if the branch has advanced.

## Execution rules

* Resolve every conflicted file listed below and verify zero unmerged paths remain (`git diff --name-only --diff-filter=U` empty).
* Complete the merge with a new commit so `.git/MERGE_HEAD` does not remain, `git status --porcelain` is empty, and `git merge-base --is-ancestor {{sync_target_sha}} HEAD` succeeds.
* Re-run local build, lint, and test checks after resolving conflicts.
* If resolving conflicts changes an identifier in the PR title or summary (for example, an ADR number), return the corrected `pr_title` and/or the full replacement `pr_summary_bullets`. Leave unchanged fields `null`.
* Do **not** run `git push`, force-push, rebase onto `{{base_branch}}`, or run mutating `gh` commands; the outer runner pushes the merge commit, updates PR metadata, and posts the `sync` attempt marker.
* If resolving the conflict requires a product or architectural decision, abort the merge and set `status: "unresolvable"` with a concrete `blocking_reason`.

## Repository context

### Agent guide

{{agents_guide}}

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

## Conflict context

### Pull request title

{{pr_title}}

### Pull request description

{{pr_body}}

### Conflicted files

{{conflict_files}}
