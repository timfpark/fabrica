---
title: fabrica-core
description: Pure, I/O-free Contract crate owning Fabrica configuration, domain types, secret redaction, routing, and diagnostic calculations
author: Tim Park
ms.date: 2026-12-10
ms.topic: reference
keywords:
  - rust
  - contract
  - fabrica-core
estimated_reading_time: 1
---

## Overview

* **Crate kind:** Contract (library only)
* **Workspace dependencies:** None

`fabrica-core` owns Fabrica's pure, synchronous, I/O-free domain types and calculations shared across runner adapters and future telemetry services:

* `config`: `.fabrica/config.yml` (`version: 1`) schema, strict precedence merging (`CLI > env > YAML > defaults`), validation, `runner.min_version` checking, and cross-model diversity checks.
* `stage`: Exhaustive seven-stage lifecycle enum (`readiness` through `followup`) and workspace mode metadata.
* `secret`: `SecretString` (redacted `Debug`, zeroized on drop) and `SecretRedactor`.
* `routing`: Deterministic ADR 0002 human-owner fallback resolver.
* `diagnostics`: Tool version parsing, `copilot --help` capability probing, `settings.json` sandbox checks, read-only token/App permission validation, and Backlog Issue discovery rules.
* `http`: `gh api --include` response parsing (`ETag`, `Date`, `X-RateLimit-*`, `Retry-After`) and adaptive jittered backoff math.
* `worktree`: Canonical `issue/<n>-<slug>` branch naming and ADR 0003 untrusted-folder path validation.
