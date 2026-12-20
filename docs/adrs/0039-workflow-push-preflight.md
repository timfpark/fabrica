---
title: "ADR 0039: Workflow Push Preflight"
description: Check the publishing identity before implementing an explicit Actions workflow edit
ms.date: 2026-12-19
ms.topic: concept
subsystems:
  - agent
  - config
  - repo
---

## Decision summary

* Status: Accepted (2026-12-19); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (trusted workflow scope and the transition from readiness to implementation).
* Subsystems: `agent`, `config`, `repo`
* For [declared workflow edits](../operations.md#publishing-workflow-edits), require verified publisher access after `ready` and before Stage 3. Missing or uncertain rights trigger the existing issue handoff, not an implementation attempt.

## Decision

Issues #217 and #250 reached a rejected push. A human merge decision cannot rescue an unpublished branch. Use `agents.workflow_edit_issues` from trusted repository configuration, empty by default. A maintainer must keep this list current, but it avoids guessing from untrusted issue text, model output or a general human merge label. It needs no extra model, GitHub label or expansion of baseline App permissions.

Check the runner's HTTPS push destination and the App provider used for Git, not the read-only Copilot identity. Require both the current repository token and a fresh read of the matching installation to support writing contents and workflows. This costs one installation GET in the cached case, with normal token renewal and existing HTTP timeouts. Static credentials and ambiguous evidence cannot establish support. Do not attempt a test push.

Use the existing `needs-human` hold, human routing and locked backlog release. The hold excludes repeat claims while unrelated issues remain eligible. Count prevented launches, not hypothetical savings. The preflight does not guarantee publication: scope or grants may change. Keep branch checks, push rejection handling, peer review and the manual workflow merge gate.
