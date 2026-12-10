---
title: fabrica-github
description: Implementation crate providing the deterministic gh CLI wrapper, GitHub App read-only verification, and GitHub-backed routing
author: Tim Park
ms.date: 2026-12-10
ms.topic: reference
keywords:
  - rust
  - implementation
  - github
  - gh cli
estimated_reading_time: 1
---

## Overview

* **Crate kind:** Implementation (library only)
* **Workspace dependencies:** `fabrica-core`

`fabrica-github` encapsulates GitHub API and `gh` CLI side effects per ADRs 0002, 0003, and 0004:

* `gh`: Deterministic `gh` CLI wrapper enforcing `GH_TOKEN` identity while stripping `COPILOT_GITHUB_TOKEN` and `COPILOT_PROVIDER_*`, supporting conditional `ETag`/`If-None-Match` (`304 Not Modified`) caching, adaptive jittered rate-limit backoff, and HTTP `Date` response header exposure.
* `app`: Pure-Rust RS256 JWT signing and `rustls`-backed GitHub App installation verification, short-lived read-only token minting and revocation (`DELETE /installation/token`), and `GitHubReadOnlyCredentialProvider`.
* `routing`: GitHub-backed human-owner resolution combining issue author, `needs-triage` timeline unlabel events, and Backlog Issue creator queries.
