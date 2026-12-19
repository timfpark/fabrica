---
title: Stage 5c Conflict Resolution Prompt
description: Built-in Fabrica prompt template for Stage 5c (conflict_resolution) merging the default branch cleanly
stage: conflict_resolution
schema_version: 1
---

## Objective

You are executing Stage 5c (`{{stage}}`) for repository `{{repo}}` on Pull Request #{{pr_number}} (branch `{{head_branch}}`, head `{{head_sha}}`, base `{{base_branch}}`, attempt {{attempt_number}} of {{max_attempts}}) for GitHub Issue #{{issue_number}}.

Resolve all merge conflicts with `origin/{{base_branch}}` while preserving both the upstream changes on `{{base_branch}}` and the intent of Issue #{{issue_number}}.

## Execution rules

* Resolve every conflicted file listed below and verify zero unmerged paths remain (`git diff --name-only --diff-filter=U` empty).
* A new ADR can conflict even when Git merged cleanly. Follow the runner's allocation plan and the repository ADR checklist. Keep the winning record and unrelated history, move only the losing proposal (same slug), and update its title/frontmatter, index, amendment links in both directions, affected references, PR title and summary together. Inspect link targets and the original PR diff; never globally replace a number. Return `unresolvable` for ambiguous references, incomplete evidence or a hold. If there is no merge in progress, commit the semantic repair normally.
* Complete the merge commit cleanly so `.git/MERGE_HEAD` does not remain, `git status --porcelain` is empty, and `origin/{{base_branch}}` is an ancestor of `HEAD`.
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
