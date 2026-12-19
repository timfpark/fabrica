---
title: "ADR 0037: Reusable GitHub Actions Workflows and One-Cycle Agents"
description: Define read-only validation and event-driven Fabrica runs on GitHub-hosted runners, including caller trust, credential isolation and per-agent serialization.
ms.date: 2026-12-19
ms.topic: concept
subsystems:
  - repo
  - deploy
  - agent
  - config
---

## Decision summary

* Status: Accepted (2026-12-19); amends [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) (allow optional one-cycle agents in GitHub Actions, not continuous polling).
* Subsystems: `repo`, `deploy`, `agent`, `config`
* Publish two opt-in `workflow_call` contracts: `fabrica-check.yml` validates repository state without secrets; `fabrica-run-once.yml` wakes one agent on the trusted default branch. Events never select work or authorize writes.
* Serialize by repository and agent without cancelling active work. Keep the runner lease and independent peer identities. Never execute untrusted code in a workflow holding agent credentials.

## Context

Always-on pools keep tools and caches warm but require an operator even when
the queue is empty. The serverless alternative uses a fresh hosted runner
per wakeup. [`fabrica run --once`](../cli.md#fabrica-run) already
runs one foreground cycle without a background sweep. It may find nothing,
wait for CI or leave work for another cycle. It does **not** process a named
event or guarantee delivery of one issue.

Two properties rule out a simple wrapper. A review can refer to a fork or
run against a PR merge ref. Even after a clean checkout, the
[runner](../../crates/fabrica-agent/src/runner.rs) and
[convergence loop](../../crates/fabrica-agent/src/stage5.rs) can execute
local checks in changed worktrees. This record defines release requirements,
not shipped workflows or a new security guarantee for the current CLI.

## Decisions

### Reusable workflow contracts

Publish both under `timfpark/fabrica/.github/workflows/` with
`on: workflow_call`. The adopter owns a small, reviewed caller, its event
filters and permissions. Both callees target only `github.repository`, run
on fresh GitHub-hosted runners and report through the job conclusion and a
redacted summary. Neither accepts a repository, ref, command, runner label,
binary URL or arbitrary CLI arguments. Neither exports credentials or files.

**`fabrica-check.yml`** takes no inputs or secrets. Grant `GITHUB_TOKEN`
only `contents: read` and `issues: read`. At the resolved default-branch SHA:

1. Parse `.fabrica/config.yml` with the released schema and check runner compatibility.
2. Render each stage with synthetic context, checking `.fabrica/prompts/` overrides, placeholders and the immutable envelope without calling Copilot.
3. Resolve the configured Backlog Issue and validate its live body with the shared [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) parser. Use [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) Markdown stripping and accept delimiters only there. Report malformed rows by location, not content.

Fail on invalid, ambiguous, unsupported or unreadable state, including
malformed rows. Never claim, lock, repair or run repository scripts. This
requires a packaged validator using the existing parsers; `doctor --offline`
alone cannot check a live backlog. Success covers that snapshot, not a PR
head, agent permissions or delivery readiness.

**`fabrica-run-once.yml`** requires one string input, `agent`, the canonical
writer App login (`<slug>[bot]`) from the caller's fixed roster. Grant
`GITHUB_TOKEN` only `contents: read` and `actions: read` for bootstrap and
run verification. Bind the job to a preconfigured, default-branch-only
`fabrica-<slug>` environment in the adopting repository. Supply `AGENT_APP_ID`
and `READ_APP_ID` as environment variables and `AGENT_APP_PRIVATE_KEY`,
`READ_APP_PRIVATE_KEY` and `COPILOT_GITHUB_TOKEN` as environment secrets.
Do not forward caller secrets or use `secrets: inherit`. Reject unknown
agents, missing protection or credentials, and mismatched bot identities.

Run exactly one `fabrica run --once --repo <owner>/<repo>` with normal
preflight, selection, claims and human gates. A clean exit, including idle,
is success, not proof of merge. Fail on nonzero exit, timeout or interruption;
surface duplicate instance (`78`) without retry. Do not enable self-update.

### Caller and event trust

Protect callers, environments, policy and prompts with human review.
Forbid `pull_request_target`, even for forks with maintainer approval.
Allow only these repository signals:

* `issues` on selected transitions such as labeling, and `schedule` for missed wakeups.
* `workflow_dispatch` by an authorized operator on the default branch only.
* `workflow_run` on completion of explicitly allowed CI workflows. Verify the source repository, workflow ID, event and run via GitHub; exclude the agent callers themselves.
* `pull_request_review` submissions via a **secretless** notification workflow only. Its completion wakes the protected default-branch caller through the same `workflow_run` checks. Never call the privileged job from the review ref.

In a secretless job, verify the caller workflow path and default-branch
ref, repository, agent and event against trusted policy before scheduling
the protected job. Reject fork sources,
unexpected refs and unverifiable provenance. A trusted notification is not
trusted content. Never interpolate payloads into shell, consume upstream
artifacts or caches, or treat a conclusion as CI evidence. Re-read GitHub
for current eligibility and exact-head checks.

### Credential and execution boundaries

1. Resolve `origin/<default>` from live repository metadata. Check out that exact commit with clean history sufficient for merge bases and `persist-credentials: false`. Never bootstrap from the event SHA, PR head or merge ref. Load policy and prompts only from the trusted default branch.
2. Use `actions/create-github-app-token` with the separate read App, restricted to this repository and required read permissions. Pass the short-lived token as `FABRICA_GITHUB_READ_TOKEN` for stage reads. Bound the cycle by its remaining lifetime, revoke at job end and fail on expiry rather than lending writer access.
3. Keep the writer key in a temporary `0400` file outside all worktrees, accessible only to the trusted outer runner. Use the [ADR 0006](./0006-github-app-agent-identities.md) App ID/key provider for verified bot identity and refreshed, repository-scoped installation tokens. Grant only required delivery permissions, never administration or ruleset bypass. Do not put an installation token in the machine-user `GH_TOKEN` path: [identity discovery](../../crates/fabrica-github/src/gh.rs) there calls `/user`.
4. Keep the Copilot Requests credential separate in isolated stage sessions. Never pass App keys, writer tokens or Git helpers to stages. Remove temporary credentials on every exit and discard the VM. Exclude keys, tokens, prompts, payloads and worktrees from logs, summaries, artifacts and caches.

**A secret-bearing workflow must never execute untrusted PR or generated
code**, including through model tools, hooks, local actions, dependency
installers, builds or tests. Treat changed trees as data only. Require an
enforced tool policy that prevents arbitrary execution, not a prompt,
environment scrubbing or a second step on the same runner. Run untrusted
tests only in independent, secretless CI. Keep peer review static; peers
read author evidence from GitHub pinned to the PR and head, not shared
disk. Compare baselines at `effective_base_sha`, never from the PR tree.

Do not publish the privileged workflow until the released runner can
enforce this boundary across all reachable stages. Reject incompatible
configurations **before claiming**, including required local execution
that cannot be isolated. Never silently drop a pre-push gate or substitute
later CI for it. Use an always-on deployment for such repositories.

### Serialization and recovery

Set job concurrency in the callee only, across all wakeup sources:

```yaml
concurrency:
  group: fabrica-once-${{ github.repository_id }}-${{ inputs.agent }}
  cancel-in-progress: false
```

GitHub can replace a pending run; do not assume FIFO or one run per event.
Keep both [ADR 0013](./0013-runner-process-lifecycle-singleton-locking-and-supervision.md)
locks enabled because Actions cannot fence a container on another host.
Never delete another holder's lease. After a crash, normal lease recovery
and fresh GitHub reads govern resumption.

Include the canonical agent in the protected job name. Use Actions job
start times to record attempts, including failed startup and timeouts.
Before automatic retries, check the previous attempt for that agent
across triggers and enforce `polling.interval_seconds` as a cooldown.
If history is unavailable, fail closed. Do not self-dispatch on failure.
The next eligible event or scheduled sweep retries discovery, not a stale
mutation. Wake distinct authors and peers so pending reviews can progress.

### Distribution and adoption

Recommend `timfpark/fabrica/.github/workflows/fabrica-check.yml@v1` and
`timfpark/fabrica/.github/workflows/fabrica-run-once.yml@v1`. Advance the
major tag only to compatible SemVer releases. Breaking input, permission
or trust changes require a new major. Pin every internal action, including
checkout and App token creation, to a reviewed full commit SHA and the
Fabrica runtime to a verified release digest. Security-sensitive adopters
should replace `@v1` with the reviewed release commit's full SHA and review
each update; a major tag moves.

Keep adoption opt-in. For new and existing repositories, start with
validation, provision protected environments separately, then dispatch an
idle canary before enabling automatic wakeups. Verify denied refs cannot
access secrets and overlapping calls serialize. Rerunning onboarding must
not enable callers or overwrite opt-outs. Disable callers and let active
leases drain before returning the same identities to a pool.

## Alternatives considered

* A long-running Actions polling loop consumes idle minutes and eventually hits the job limit. Keep continuous polling on hosts or containers instead.
* Direct privileged review triggers or restoring PR build artifacts would reduce startup time but let contributors influence execution beside secrets.
* One shared bot or repository-wide queue would simplify setup but prevent independent self-excluding reviews or serialize unrelated agents.

## Consequences

Intermittent teams avoid idle infrastructure but pay for startup, CI waits
and repeated tool downloads. Prefer the released runtime over compiling
Fabrica per wakeup. In separate CI, cache Cargo registry downloads and npm
package downloads by platform, toolchain and lockfile digest. Keep trust
domains separate; never restore PR caches, `target/` or `node_modules/`
into privileged jobs.

Author, reviewer and author again may each wait for a new runner or the
next schedule. Busy teams and repositories with expensive local gates
benefit more from warm, always-on container pools and lower peer latency.
Neither deployment changes the review quorum or merge policy.
