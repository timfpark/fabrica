---
title: "ADR 0037: Repository Provisioning Through the Fabrica CLI"
description: Retire the standalone shell bootstrap in favor of the configuration-aware native provisioning commands.
ms.date: 2026-12-19
ms.topic: concept
subsystems:
  - tools
  - backlog
  - config
---

## Decision summary

* Status: Accepted (2026-12-19); amends [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) (starter table source only) and amends [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) (retires the standalone shell bootstrap).
* Subsystems: `tools`, `backlog`, `config`
* Use [`fabrica onboard`](../cli.md#fabrica-onboard) for guided setup and upgrades. Use [`fabrica init --dry-run`](../cli.md#fabrica-init) for a noninteractive preview.
* Keep the existing provisioning rules and six-column Backlog Issue table. Both commands use the [same GitHub provisioning code](../../crates/fabrica-github/src/init.rs).

## Why retire the shell bootstrap?

The shell implementation treated a missing `fabrica:backlog` label match as
permission to create an issue. That could duplicate a backlog selected by
number or custom label, or create an unwanted issue for a Projects v2 repository.
Maintaining a second configuration parser and provisioning path would risk
repeating that mistake.

A compatibility wrapper around `init` would also change the scope of writes:
`init` scaffolds local files as well as provisioning GitHub resources. Operators
must now install the CLI or use Rust to [run it from source](../../tools/README.md#repository-provisioning)
and review the plan in the target checkout.
