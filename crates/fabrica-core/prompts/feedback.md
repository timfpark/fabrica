---
title: Stage 5a Review Feedback Prompt
description: Built-in Fabrica prompt template for Stage 5a (feedback) addressing peer review comments
stage: feedback
schema_version: 1
---

## Objective

You are executing Stage 5a (`{{stage}}`) for repository `{{repo}}` on Pull Request #{{pr_number}} (branch `{{head_branch}}`, head `{{head_sha}}`, review round {{review_round}} of {{max_review_rounds}}) for GitHub Issue #{{issue_number}}.

Assess and address every unresolved peer review thread below.

## Execution rules

* Every unresolved review thread ID provided in `review_threads` MUST receive an explicit disposition entry (`implemented`, `declined`, or `deferred`) with a clear `rationale`.
* Implement valid bug fixes, missing tests, and specification gaps; verify locally; and create clean Conventional Commit(s) so `git status --porcelain` is empty.
* Decline feedback only with concrete technical or ADR evidence.
* Mark out-of-scope improvements as `deferred` so Stage 7 follow-up discovery can evaluate them after merge; never create issues directly.
* Set `commits_created` accurately to match whether you committed new changes beyond `{{head_sha}}`.
* Do **not** run `git push` or mutating `gh` commands; the outer runner pushes commits and posts itemized thread replies.
* Set `status: "blocked"` with a concrete `blocking_reason` if human intervention is required.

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

## Pull request and review feedback

### Pull request title

{{pr_title}}

### Pull request description

{{pr_body}}

### Unresolved review threads

{{review_threads}}
