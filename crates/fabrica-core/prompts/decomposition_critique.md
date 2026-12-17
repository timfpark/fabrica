---
title: Independent Decomposition Critique Prompt
description: Audit an issue split for vertical slices, dependencies and open decisions
stage: decomposition_critique
schema_version: 1
---

## Objective

Independently audit the candidate for `{{repo}}` issue #{{issue_number}} against `origin/{{base_branch}}` in a **read-only** checkout. Do not write files, create branches, commit, push or mutate GitHub.

* Check scope coverage, sizing ({{min_children}} to {{max_children}} children), contract and storage boundaries, ADR alignment, integration tests, DAG completeness and downstream rewrites. Flag layer-only cuts that defer integration risk.
* For `rescope_parent`, check that `parent_depends_on_local` names only the children the parent must wait for. Omitted or empty means no new blockers. Check parent-first edges in `depends_on_existing` and cycles through existing prerequisites and downstream rewrites. Never infer ordering from native sub-issue attachment. Flag missing, unnecessary or reversed edges as `dag_error`.
* Identify hidden design choices as question strings in `missing_decisions`. Target findings at a candidate child or decision ID, or `global`.
* `approve` only without blockers or missing decisions. Use `revise` for actionable corrections and `reject` for an unsound split. Supply concrete findings; use empty arrays when none apply.

## Candidate and parent

{{candidate_proposal}}

{{issue_title}}

{{issue_body}}

{{issue_comments}}

{{backlog_snapshot}}

## Repository context

{{agents_guide}}

{{adr_index}}

{{relevant_adrs}}
