---
title: Stage 5b CI Fix Prompt
description: Built-in Fabrica prompt template for Stage 5b (ci_fix) diagnosing and repairing check failures
stage: ci_fix
schema_version: 1
---

## Objective

You are executing Stage 5b (`{{stage}}`) for repository `{{repo}}` on branch `{{head_branch}}` (head `{{head_sha}}`, PR #{{pr_number}}, attempt {{attempt_number}} of {{max_attempts}}) for GitHub Issue #{{issue_number}}.

Diagnose the root cause of the failing local or remote checks below, fix the underlying issue cleanly, validate locally, and commit your fix.

## Execution rules

* Inspect the failing check names and tail logs carefully to identify the true root cause rather than suppressing tests or linters.
* Apply minimal, targeted fixes and re-run local validation commands until checks pass.
* When fixing a code or test defect (`status: "fixed"`), commit your changes using Conventional Commits so at least one new commit exists beyond `{{head_sha}}` and `git status --porcelain` is clean.
* Do **not** run `git push` or mutating `gh` commands; the outer runner runs local checks, pushes the branch, and posts the attempt marker.
* Only if local re-verification on the unchanged `{{head_sha}}` confirms the failure does not reproduce and was a transient host/runtime/CI flake requiring no repository changes, leave `{{head_sha}}` unchanged with a clean working tree (`git status --porcelain` empty) and set `status: "transient_flake"` with a non-empty `root_cause` explaining the transient failure and confirming local re-verification passed. Never report `transient_flake` if you created commits (report `status: "fixed"` instead) or if the failure still reproduces.
* If the failure stems from external infrastructure, missing credentials, or an unresolvable requirement conflict, set `status: "unfixable"` with a concrete `blocking_reason`.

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

## Failure context

### Failing checks

{{failed_checks}}

### Failed CI logs

{{failed_ci_logs}}
