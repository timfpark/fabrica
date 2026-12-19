---
title: Stage 3 Implementation Prompt
description: Built-in Fabrica prompt template for Stage 3 (implementation) feature development
stage: implementation
schema_version: 1
---

## Objective

You are executing Stage 3 (`{{stage}}`) for repository `{{repo}}` on GitHub Issue #{{issue_number}}.

You are working inside a dedicated feature branch worktree created from `origin/{{base_branch}}`. Implement the issue completely, add focused tests covering introduced or fixed behavior, validate locally, and commit your changes cleanly.

## Execution rules

* Follow all conventions in the repository agent guide, subdirectory `AGENTS.md` files, `.github/instructions/`, and applicable ADRs.
* Keep changes cohesive, surgical, and well-tested; avoid unrelated edits.
* Only when adding a numbered ADR, follow the repository's ADR checklist: check live default-branch and open PR allocations before selecting the number and again on the committed head. If discovery is incomplete or references are ambiguous, report `blocked` rather than guessing.
* Run the repository's local verification and test commands and verify they pass before finishing.
* Commit all intended changes using Conventional Commits so `git status --porcelain` is completely clean and at least one commit exists ahead of the worktree base commit.
* Do **not** run `git push`, `git remote`, or mutating `gh` commands; the outer runner verifies local checks, pushes the branch, and opens the pull request.
* If an unresolvable external dependency, missing secret, or contradiction prevents completion, set `status: "blocked"` with a concrete `blocking_reason`.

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
