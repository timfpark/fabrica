---
title: "ADR 0033: Isolated Supervisor Builds"
description: Pin automatic run-agent builds and update baselines to the same fetched commit without changing the contributor checkout
ms.date: 2026-12-18
ms.topic: concept
subsystems:
  - tools
  - agent
---

## Decision summary

* Status: Accepted (2026-12-18); amends [ADR 0013](./0013-runner-process-lifecycle-singleton-locking-and-supervision.md) (replace guarded pulls and local fallback with isolated automatic builds).
* Subsystems: `tools`, `agent`
* Under the existing update lock, fetch the selected branch into `refs/fabrica/run-agent/source` and resolve it to a commit. Use that commit for the detached build, verified per-SHA binary and full update baseline. Retry failed preparation without launching a fallback.
* Only `--no-pull` builds the contributor's files. Keep its Cargo outputs and cache separate from automatic builds. Preserve phase boundaries, singleton locks and exit codes.

## Context

Skipping a pull protected local edits but let a feature build start with the
remote tip as its baseline. The runner could then miss an update it had never
actually installed. Requiring a clean default branch would instead stall
updates whenever a contributor was working.

## Decision and trade-offs

A private fetch destination avoids racing unrelated writes to `FETCH_HEAD`.
On a cache miss a fresh worktree shares Git objects without sharing the
contributor's index, files or Cargo outputs. Verify the detached commit and
clean tree before building, then verify the staged binary's version before
atomic publication. Peers recheck the cached version under the same lock.
The runner still polls from the original repository, not the temporary tree.

Compared with a persistent build checkout this costs an extra checkout per
uncached revision but avoids resetting or trusting leftover files. Remove the
owned worktree before releasing the lock, including on build failure. A hard
kill can leave a detached tree for [operator cleanup](../../tools/README.md#migrating-and-verifying-local-supervisors).
