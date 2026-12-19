---
title: "ADR 0036: Retire the Pool Wrapper"
description: Use the native pool command directly without migrating existing GitHub App pools or keys.
ms.date: 2026-12-19
ms.topic: concept
subsystems:
  - tools
  - agent
---

## Decision summary

* Status: Accepted (2026-12-19); amends [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) (remove the pool wrapper from the repository tools) and amends [ADR 0006](./0006-github-app-agent-identities.md) (end command forwarding, retain pool file compatibility).
* Subsystems: `tools`, `agent`
* Retire `tools/agent-pool`. Use `fabrica pool` or `./tools/cli pool` from source.
* Keep version 1 `pool.json` files and existing PEM keys in place.

## Rationale and consequences

Since [#103](https://github.com/timfpark/fabrica/issues/103), the wrapper
only warned and forwarded arguments to the native CLI. Its only remaining
caller in the repository was its own compatibility test.

Keeping the wrapper would spare external scripts an edit but require us to
maintain a second way to select the executable. Instead, callers
[choose the executable directly](../../tools/README.md#pool-command-migration)
and keep their arguments. The [native CLI tests](../../crates/fabrica-runner/tests/pool.rs)
cover JSON roster output and environment generation from legacy pools.
