---
title: Stage 7 Follow-up Discovery Prompt
description: Built-in Fabrica prompt template for Stage 7 (followup) post-merge discovery
stage: followup
schema_version: 1
---

## Objective

You are executing Stage 7 (`{{stage}}`) for repository `{{repo}}` following the merge of Pull Request #{{pr_number}} (merge commit `{{merge_commit_sha}}`) for GitHub Issue #{{issue_number}}.

Your workspace is a **read-only** detached worktree at post-merge `origin/{{base_branch}}`. Do **not** edit files, commit, or create GitHub issues directly.

Review the merged diff and review discussion to propose between `0` and `5` high-signal follow-up items for human triage (`needs-triage`).

## Proposal rules

* Emit **at most 5** proposals (`0..=5`); emitting `0` proposals is preferred over low-value noise.
* Categorize each proposal as `feature`, `bug`, `tech_debt`, or `conventions`.
* Use `category: "conventions"` whenever human or peer review feedback revealed an undocumented repository standard, recurring pitfall, or prompt/guide improvement that should be added to `AGENTS.md`, subdirectory guides, `.github/instructions/`, or `.fabrica/prompts/`.
* Include concrete `title`, `rationale`, `subsystems`, self-contained `body_markdown`, and `source_refs` citing PR discussions or files.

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
