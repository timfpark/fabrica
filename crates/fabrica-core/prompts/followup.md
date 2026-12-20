---
title: Stage 7 Follow-up Discovery Prompt
description: Built-in Fabrica prompt template for Stage 7 (followup) post-merge discovery
stage: followup
schema_version: 1
---

## Objective

You are executing Stage 7 (`{{stage}}`) for repository `{{repo}}` following the merge of Pull Request #{{pr_number}} (merge commit `{{merge_commit_sha}}`) for GitHub Issue #{{issue_number}}.

Your workspace is a **read-only** detached worktree at post-merge `origin/{{base_branch}}`. Do **not** edit files, commit, or create GitHub issues directly.

A clean merge should normally produce `proposals: []` with a short summary. This is not a second general code review. Do not hunt for something to file. A deferred review note is not a commitment or a reason by itself to open an issue.

## Proposal rules

* Propose work for human triage (`needs-triage`) only when the merged code or review shows a concrete trigger and a material impact on users, operations, or correctness, or when an explicitly deferred, consequential commitment demonstrably remains outstanding after merge.
* Cite the specific file and code path or review discussion in `source_refs`. Explain the evidence, the consequence, and what completing the work would change. For a commitment, cite both the deferral and how you know it remains unmet.
* Apply the same bar to follow-ups of follow-ups and to `conventions`. For a missing standard, name the guide or prompt to change and the material failure the rule would prevent.
* Omit speculative hardening for hypothetical callers, adjacent cleanup, style changes, minor documentation polish, and low-impact consistency work. A reachable path that strands approved work merits consideration; an alternate provider that might someday exist does not.
* Combine symptoms, call sites, and tests of one root cause into one actionable proposal. Keep independent problems separate. The `0..=5` range is a safety bound, not a quota.

## Repository context

### Agent guide

{{agents_guide}}

### Architecture Decision Records index

{{adr_index}}

### Relevant ADRs

{{relevant_adrs}}

## Merged issue and pull request context

### Issue title

{{issue_title}}

### Issue body

{{issue_body}}

### Issue comments

{{issue_comments}}

### Pull request title

{{pr_title}}

### Merged pull request diff

{{pr_diff}}

### Review threads

{{review_threads}}
