---
title: "ADR 0006: GitHub App Agent Pool Identities, Bot-Safe Claiming, and Automated Provisioning"
description: Defines per-agent GitHub App identities with auto-refreshing installation tokens, bot-safe Stage 1 and Stage 4 claiming, and automated Spanish A-Z pool provisioning via fabrica pool
author: Tim Park
ms.date: 2026-12-12
ms.topic: concept
subsystems:
  - agent
  - backlog
  - config
  - tools
keywords:
  - adr
  - github app
  - agent identities
  - bot claiming
  - provisioning
  - agent pool
estimated_reading_time: 8
---

## Decision summary

* Status: Accepted (2026-12-11); amended 2026-12-12 to establish `fabrica pool` as the canonical operator CLI entrypoint (delegating `tools/agent-pool` to `fabrica pool`); amended 2026-12-13 by [ADR 0013](./0013-runner-process-lifecycle-singleton-locking-and-supervision.md) (generalizes ephemeral `GIT_ASKPASS` remote Git authentication across all `fetch` and `push` operations with per-operation token resolution and `update_repo_dir` credential isolation); amended 2026-12-12 by [ADR 0015](./0015-periodic-security-review-workflow-topology.md) (adds optional `repository_advisories: write` GitHub App permission for private advisory draft filing); amended 2026-12-13 by [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) (requires trusted-pool verification for cross-agent `fabrica:review-claim` markers and adds `FABRICA_TRUSTED_AGENT_LOGINS` to `fabrica pool env` plus startup/`fabrica doctor` warnings); amends [ADR 0002](./0002-issue-agent-lifecycle.md) and [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md)
* Subsystems: `agent`, `backlog`, `config`, `tools`
* Fabrica Issue Agents support **per-agent GitHub App identities** (`FABRICA_AGENT_APP_ID` + `FABRICA_AGENT_APP_KEY_FILE`, mode `0400`) as the primary automated pool identity model alongside existing `GH_TOKEN` machine-user accounts.
* For GitHub App agents, `fabrica-github` resolves actor identity via `GET /app` (`<slug>[bot]`), verifies required repository write permissions (`contents: write`, `issues: write`, `pull_requests: write`, `actions: write`), proactively caches and refreshes repository-scoped installation tokens (`ghs_...`) five minutes before their one-hour expiry, registers every refreshed token with the `SecretRedactor`, and injects the live token into both `gh` subprocesses and `GIT_ASKPASS` (`x-access-token`) Git pushes.
* Because GitHub rejects assigning ordinary `[bot]` accounts to issues or pull requests, `[bot]` actors use a **bot-safe claiming protocol** while preserving native GitHub `assignees` for human escalations (`needs-human`, `needs-clarification`, Stage 6 human merge gate) and `GH_TOKEN` user accounts:
  * **Stage 1 Tier 3 (issue claim):** `[bot]` actors skip `POST /issues/{n}/assignees` and claim directly under the atomic `refs/fabrica/locks/backlog` lease (`Owner: @<slug>[bot]`), discovering owned active issues from the Backlog Issue table and authored open PRs from `pr.author`.
  * **Stage 1 Tier 2 & Stage 4 (peer PR review claim):** `[bot]` actors claim and release peer reviews using canonical single-line PR conversation comments (`<!-- fabrica:review-claim v=1 agent=<login> sha=<40-hex> state=<claimed|released> -->`), resolving races via jitter + earliest active (unreleased, non-expired within `polling.review_claim_timeout_seconds`) marker.
* `fabrica pool` (`roster`, `provision`, `status`, `mint`, `env`) is the canonical operator CLI entrypoint automating provisioning, verification, token minting, and `.env` generation for single identities or multi-agent pools using GitHub's official App Manifest flow (`POST /app-manifests/{code}/conversions`) and a deterministic Spanish alternating male/female A→Z roster (`Alejandro`, `Beatriz`, `Carlos`, `Daniela`, `Eduardo`, `Fernanda`, ...), preserving full backward compatibility with existing `~/.config/fabrica/pools/` `pool.json` files and mode-`0400` `*.pem` keys. [tools/agent-pool](../../tools/agent-pool) delegates cleanly to `fabrica pool` with a deprecation notice.

## Context

[ADR 0001](./0001-monorepo-structure.md), [ADR 0002](./0002-issue-agent-lifecycle.md), and [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) require at least `review.required_approvals + 1` distinct repository actor identities (recommended 3–5) so peer agents can review and approve each other's pull requests without self-approval conflicts.

Operating a multi-agent pool with GitHub user accounts ("machine users") and long-lived fine-grained PATs (`GH_TOKEN`) creates substantial operational friction:

* GitHub provides no API or `gh` CLI flow to create user accounts or PATs programmatically; teams must create synthetic email addresses, manage 2FA/SSO, and consume extra organization seats.
* Long-lived PATs require manual rotation and carry broader blast radius than one-hour repository-scoped installation tokens.
* GitHub Apps solve all of these issues and can be registered nearly click-free via GitHub's App Manifest flow, trigger GitHub Actions CI workflows on push/PR, and submit `APPROVE` reviews that count toward branch protection required approvals.

However, three GitHub platform differences prevented GitHub App identities from working out of the box in the initial runner:

1. `GET /user` returns HTTP `403 Resource not accessible by integration` for GitHub App installation tokens.
2. GitHub rejects assigning regular `[bot]` GitHub Apps to issues or pull requests via `/issues/{n}/assignees`.
3. Installation access tokens expire after 1 hour and must be refreshed automatically over long-running `fabrica run` loops.

## Decisions

### 1. Dual agent credential contract (`FABRICA_AGENT_APP_ID` + `FABRICA_AGENT_APP_KEY_FILE` or `GH_TOKEN`)

Each agent process authenticates repository operations via one of two mutually clear modes:

* **Preferred (GitHub App):** Set `FABRICA_AGENT_APP_ID` and `FABRICA_AGENT_APP_KEY_FILE` (RSA PEM private key, mode `0400`). Startup checks (`fabrica doctor` and `fabrica run`) verify:
  1. Both variables are set together and the PEM key signs a valid RS256 App JWT.
  2. `GET /app` resolves the App's canonical slug and actor login (`<slug>[bot]`).
  3. `GET /repos/{owner}/{repo}/installation` confirms the App is installed on the target repository with `contents: write`, `issues: write`, `pull_requests: write`, and `actions: write`.
  4. `AgentAppTokenProvider` mints a repository-scoped installation token (`POST /app/installations/{id}/access_tokens`), caches it in memory, proactively refreshes it when fewer than 300 seconds remain before `expires_at`, registers every newly minted token in `SecretRedactor`, and supplies the live token to both `GhClient` subprocesses and `GitWorkspacePort::push_branch` (`GIT_ASKPASS` with username `x-access-token`).
* **Fallback (machine user):** Set `GH_TOKEN` (existing behavior). `fabrica doctor` resolves identity via `GET /user` and confirms `COPILOT_GITHUB_TOKEN != GH_TOKEN`.

Copilot CLI isolation ([ADR 0003](./0003-stage-prompts-contracts-observability.md)) remains unchanged: neither `GH_TOKEN` nor `FABRICA_AGENT_APP_*` nor any minted installation token is ever exposed to `copilot` subprocesses.

### 2. Bot-safe Stage 1 and Stage 4 claiming protocol

When the authenticated actor login ends with `[bot]` (case-insensitive):

* **Stage 1 Tier 3 (issue claiming):** Skip `POST /repos/{owner}/{repo}/issues/{n}/assignees` and acquire the atomic `refs/fabrica/locks/backlog` lease directly to write `Owner: @<slug>[bot]` and `Outcome: In progress` in the central Backlog Issue. Sole ownership is enforced by combining `refs/fabrica/locks/backlog` write serialization with the in-lock atomic check-and-claim preconditions defined in [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) (verifying `Owner` is still empty or already `@<slug>[bot]`, the individual issue is still open with zero assignees and no blocking labels, and the repo-wide CONWIP cap is not exceeded before patching), paired with pre-write lock fencing and post-write verification. Lock serialization alone is insufficient because two bots can pass pre-lock scans concurrently and acquire the lock sequentially; the in-lock preconditions ensure the second bot aborts cleanly (`work.claim_lost`) without overwriting the first bot's claim.
* **Stage 1 Tier 1 (resume and authored PR advancement):** Discover owned active issues from the central Backlog Issue (`Owner == @<slug>[bot]` with non-terminal outcome) and discover authored open PRs via `pr.author == @<slug>[bot]`, enforcing `limits.max_active_issues_per_agent` across the merged owned-issue set.
* **Stage 1 Tier 2 & Stage 4 (peer PR review claiming):** Claim and release peer PR reviews via canonical single-line PR conversation comments:

  ```html
  <!-- fabrica:review-claim v=1 agent=<slug>[bot] sha=<40-hex> state=claimed -->
  <!-- fabrica:review-claim v=1 agent=<slug>[bot] sha=<40-hex> state=released -->
  ```

  Claim comments are parsed after stripping fenced code blocks (matching [ADR 0003](./0003-stage-prompts-contracts-observability.md) attempt-marker hardening). A claim is active for `(pr, head_sha)` when an agent's latest marker for that `head_sha` is `state=claimed` and its timestamp is within `polling.review_claim_timeout_seconds`. On concurrent claims, agents pause for randomized jitter, re-read PR comments uncached, and the earliest active claim (tie-broken by lowest comment ID) wins; losing peers post `state=released` and move on. On Stage 4 completion, stale discard, or terminal failure, the reviewer posts `state=released`.
* **Human escalations unchanged:** Escalations (`needs-human`, `needs-clarification`, Stage 6 human merge gate) still assign the resolved **human** owner via native GitHub `assignees` while skipping bot self-unassignment.

`GH_TOKEN` user-account agents retain the exact existing native assignee protocol from [ADR 0002](./0002-issue-agent-lifecycle.md).

### 3. Automated pool provisioning (`fabrica pool`) and Spanish A→Z roster

`fabrica pool` is a first-class subcommand of the static `fabrica` CLI binary (requiring no external runtime such as Node.js) providing:

* `roster`: Lists deterministic agent identities following the repository's Spanish factory theme, starting at `A` and alternating male and female names (`Alejandro`, `Beatriz`, `Carlos`, `Daniela`, `Eduardo`, `Fernanda`, `Gabriel`, `Helena`, `Ignacio`, `Julia`, `Kiko`, `Lucia`, `Mateo`, `Natalia`, `Oscar`, `Paula`, `Quique`, `Rosa`, `Santiago`, `Teresa`, `Ulises`, `Valeria`, `Walter`, `Ximena`, `Yago`, `Zoe`).
* `provision`: Creates a pool (`--count <n>`, default `3`) or single identity (`--name <name>`) **plus one shared strictly read-only context App** (`<prefix>-readonly`, stored as `readonly.pem` for live read-only `gh` access inside Copilot stages; opt out with `--skip-readonly` or upgrade an existing pool with `--readonly-only`) via GitHub's official App Manifest flow: starts a local `127.0.0.1` loopback HTTP server, serves an auto-submitting manifest form (`contents: write`, `issues: write`, `pull_requests: write`, `actions: write`, `metadata: read`, `public: false` for write agents; `metadata`, `contents`, `issues`, `pull_requests`, `actions`, `checks` all `read` for the shared read-only App), prints the local start URL and repository-admin GitHub identity guidance in the terminal (without auto-launching a browser unless `--open-browser` is passed), exchanges `?code=...` inside `/callback` via an unauthenticated `POST https://api.github.com/app-manifests/{code}/conversions` request (without an `Authorization` header so fine-grained `GH_TOKEN` values are never rejected), redirects that same browser tab straight to the repository installation page, and stores private keys (`0400`) and `pool.json` (`0600`) outside Git (centralized reusable pool at `~/.config/fabrica/pools/shared/` with prefix `<org-or-owner>-agent` by default, or pass `--per-repo` for a dedicated `~/.config/fabrica/pools/<owner>-<repo>/` pool).
* `status`: Verifies each provisioned write App (and the shared read-only App when configured) is installed on the target repository with expected permissions and resolves its `<slug>[bot]` identity.
* `mint`: Mints a short-lived repository-scoped installation token (`GH_TOKEN`) on demand for debugging or `gh` CLI use (`--name <agent>` or `--name readonly`).
* `env`: Emits shell or `.env` configuration mapping each agent to `FABRICA_AGENT_APP_ID` and `FABRICA_AGENT_APP_KEY_FILE`, plus `FABRICA_GITHUB_READ_APP_ID` and `FABRICA_GITHUB_READ_APP_KEY_FILE` (or `FABRICA_RO_APP_KEY_PATH` in `--format dotenv`) whenever the shared read-only App is provisioned.

Because GitHub App slugs are globally unique across `github.com`, `fabrica pool` prefixes App names by default with `<org-or-owner>-agent` for centralized pools (or `<owner>-<repo>` when `--per-repo` is passed; customizable via `--prefix`). Existing `~/.config/fabrica/pools/` directories, `pool.json` files (schema `version: 1`), and mode-`0400` `*.pem` keys created by the earlier Node.js script remain fully compatible. [tools/agent-pool](../../tools/agent-pool) is retained as a thin, deprecated wrapper that prints a deprecation notice to `stderr` and delegates to `fabrica pool` (or `./tools/cli pool` in a local checkout).

## Alternatives considered

### Machine-user accounts only

Keeping only `GH_TOKEN` machine-user accounts avoids runner changes and preserves GitHub's native `Assignees` sidebar for active agent issues. We chose to support GitHub Apps alongside machine users because machine users cannot be provisioned via API, consume enterprise seats, and require manual 2FA/PAT lifecycle management.

### GitHub Agent Apps (partner-built assignable apps)

GitHub's partner Agent Apps can be assigned directly to issues, but require enterprise partner enrollment and are not self-service for arbitrary adopting repositories. Standard private GitHub Apps with bot-safe claiming work on any personal or organization repository immediately.

## Consequences

* Teams can spin up a 3–5 agent Fabrica pool in minutes with `fabrica pool provision --count 3` instead of managing machine-user accounts and PAT rotation.
* Active bot-claimed issues and PRs appear in the central Backlog Issue `Owner` column and structured PR review-claim comments rather than GitHub's `Assignees` sidebar; human-escalated issues still use native GitHub `Assignees`.
* Repositories whose branch protection enforces `CODEOWNERS` approval on every PR path (not just generic write-access approvals) must either restrict `CODEOWNERS` to human-merge paths or continue using `GH_TOKEN` machine-user accounts.
