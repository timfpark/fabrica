---
title: "ADR 0024: GitHub App Webhooks for Runner Wakeups and Timeline Reconciliation"
description: Defines opt-in signed delivery to the telemetry API, durable deduplication, advisory SSE wakeups, direct timeline updates and polling recovery
author: Tim Park
ms.date: 2026-12-16
ms.topic: concept
subsystems:
  - agent
  - observability
  - config
  - deploy
keywords:
  - adr
  - github app
  - webhooks
  - sse
  - reconciliation
estimated_reading_time: 9
---

## Decision summary

* Status: Accepted (2026-12-16); amends [ADR 0006](./0006-github-app-agent-identities.md) (optional shared read-only App subscription and secret provisioning); amends [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) (signed webhook ingress, durable receipts, live runner hints and webhook-assisted Phase 1 reconciliation).
* Subsystems: `agent`, `observability`, `config`, `deploy`
* Subscribe **one shared read-only App**, not every writer. `fabrica-telemetry-api` verifies each delivery and durably records the minimum facts needed to update telemetry before acknowledging it.
* Send **hints, not commands**, over an explicit SSE topic. A hint can interrupt an idle or CI wait. Only a fresh GitHub read can advance work.
* Keep runner timers and conditional REST reconciliation. No public endpoint, telemetry service, ledger, App or new credential is required for polling-only operation.

## Context

At `4c18bd1`, both [App manifests](../../crates/fabrica-core/src/pool.rs) have
inactive hooks and empty event lists. An idle [runner](../../crates/fabrica-agent/src/runner.rs)
waits `polling.interval_seconds` (default 60 seconds); [Stage 5b](../../crates/fabrica-agent/src/stage5.rs)
can wait another `polling.ci_poll_interval_seconds` (30 seconds) between CI reads.
With 25 idle agents, that is 25 discovery cycles per minute before CI or
telemetry reads. Conditional requests save quota but still require a round trip.

The [timeline reconciler](../../crates/fabrica-telemetry/src/reconciler.rs)
in `fabrica-telemetry` uses the [GitHub adapter](../../crates/fabrica-github/src/timeline.rs)
to discover changes such as a human merging a handed-off PR. The API already
has a [process-local event hub](../../crates/fabrica-telemetry/src/stream.rs).
We can shorten both waits without moving claims or writes into the API.
This record specifies the design for #227, not shipped endpoints or flags.

## Decisions

### 1. Subscribe once per pool

Use the `<prefix>-readonly` context App for all selected installations in the
pool. Its existing Issues, Pull requests, Checks and Actions read permissions
cover the subscriptions below. Keep writer hooks inactive. Do not grant
administration, add a writer token to ingress or require a new App per agent.
One App has one callback and secret across its installations; designate one
receiver for it, not a URL per repository. Distinct Apps use separate receiver
configurations and secrets.

For a **new** read-only App, opt in with a paired `fabrica pool provision`
`--webhook-url` and `--webhook-secret-file` (output path). Reject incomplete
pairs, `--skip-readonly`, non-HTTPS URLs, credentials, query strings and
fragments. Set `hook_attributes.active: true`, `hook_attributes.url` and
`default_events` as follows; the loopback manifest redirect is unrelated.

* `issues`, `issue_comment`, `pull_request`, `pull_request_review`: wake discovery on issue/PR state, label, assignment, draft/readiness, head and review changes, and comment creation, edits or deletion. Include edits to the Backlog Issue.
* `check_run`, `check_suite`, `workflow_run`: use completions to recheck CI and discover newly actionable PRs. Ignore `fabrica/*` Check Runs. Do not assume the shared App receives every other App's check event or that legacy statuses generate one.

The [manifest exchange](https://docs.github.com/en/apps/sharing-github-apps/registering-a-github-app-from-a-manifest)
returns a generated `webhook_secret`. Register it with `SecretRedactor` before
diagnostics and write it atomically to a new operator-only file (`0600`)
outside the checkout. Never place it in `pool.json`, `pool env`, arguments,
dry-run output, logs or runner containers. Missing secret or failed persistence
fails setup explicitly; disable the hook in App settings until repaired.
Mount the secret read-only at the API and configure the allowed installation IDs
and repository IDs with their canonical names. For existing Apps, use App
settings to configure or rotate the secret, URL and subscriptions explicitly;
never silently re-register or overwrite them. During rotation pause delivery,
replace both ends, verify a signed delivery and backfill the gap.

Without opt-in, keep both manifests, existing pool files, offline dry runs
and local provisioning unchanged. Do not probe a callback to start a runner.

### 2. Authenticate a narrow ingress

Enable `POST /v1/webhooks/github` only with explicit operator configuration
in `fabrica-telemetry-api` (otherwise `404`; fail startup on partial configuration).
Publish only this route through a TLS reverse proxy with certificate verification,
bounded concurrency and request timeouts. Preserve body bytes and headers;
keep dashboard, SSE and ingest access private. Neither bearer tokens nor
`--allow-insecure-no-auth` bypass webhook authentication, including on loopback.

1. Require JSON with no content encoding (`415` otherwise). Bound the raw body at **1 MiB** at both proxy and handler, counting streamed bytes even without `Content-Length`. Reject overflow with `413`; never truncate, parse a prefix or split a signed delivery.
2. Require exactly one `X-Hub-Signature-256` of the form `sha256=` plus 64 hex digits. Compute HMAC-SHA256 over the exact bytes using the App secret. Compare the decoded 32-byte MAC in constant time **before** JSON parsing, deduplication or side effects. Reject missing, malformed or incorrect signatures identically (`401`); no SHA-1 fallback.
3. Require one UUID `X-GitHub-Delivery` and one `X-GitHub-Event`. Validate the event against the signed payload shape and action. Reject malformed inputs (`400`) and unconfigured installation/repository pairs or name mismatches (`403`). Dynamic discovery for REST is not an ingress allowlist. A signed `ping` can check connectivity without a repository; acknowledge it and unsupported actions with `204` and no work.
4. For supported events, persist the receipt below and return `202` within [GitHub's 10-second deadline](https://docs.github.com/en/webhooks/using-webhooks/best-practices-for-using-webhooks). Never wait for GitHub reads, projections or subscribers. On overload, timeout or failed commit return `503`, alert and recover by sweep or operator redelivery. GitHub does not automatically retry failed deliveries.

For sizing, 19 synthetic `issue_comment.created` payloads using each numbered
ADR of at most 65,536 UTF-16 code units at `4c18bd1` as **both** issue
and comment body measured 31,754 to 126,432 bytes in compact UTF-8 JSON
with minimal repository and installation fields. The cap allows over eight
times that largest sample for metadata, not all of
[GitHub's 25 MB maximum](https://docs.github.com/en/webhooks/webhook-events-and-payloads).
Large check outputs may miss the fast path; REST still sees their status.

### 3. Commit once, then process asynchronously

Add a `TelemetryStore` operation backed by forward-only SQLite and PostgreSQL
migrations. In **one transaction** insert a `github_webhook_deliveries` row
unique on `(app_id, delivery_id)` with receipt time, installation, repository,
event/action, normalized identifiers and timeline facts, initially pending.
The App ID comes from receiver configuration. A concurrent or redelivered
duplicate returns `204` without enqueueing or broadcasting again. Rollback
leaves the delivery eligible for retry. Keep completed keys through the
operator's redelivery window; never expire pending work. Purge processed
payload fields once projected.

The MAC authenticates the body, **not** the delivery ID or event headers.
Consequently receipt deduplication alone cannot ensure exactly-once effects.
Use stable domain keys and idempotent projections even after receipt expiry.
Never retain raw bodies, signatures, issue text, review prose, logs or check
output. Report counts by accepted, duplicate, rejected and failed outcome,
oldest pending age, projection lag and last successful REST sync privately;
do not copy payloads into public refs, PRs, logs or UI frames.

After commit, publish the hint independently of projection work. A crash
between commit and publish can lose a hint, not a timeline update. Drain
pending rows on startup and after receipt, serializing with REST updates per
affected issue. Record attempt time before work; on any failure retain it
for retry at the next active reconciliation tick, not a tight loop. Mark
complete only after durable effects. A crash mid-projection safely repeats
the same upserts. No Phase 2 ledger or GitHub write outbox is involved.

### 4. Interrupt waits, never authorize transitions

Opt in separately on each runner with `fabrica run --wakeup-url` and an
operator-supplied read token. The runner opens an outbound connection to
`GET /v1/stream/events?topics=wakeups&repo=acme%2Fdemo` on an operator-pinned
HTTPS origin with a separate telemetry read bearer in `Authorization`.
Never derive a credential destination from repository content, follow redirects
with credentials, put tokens in URLs or forward them to stage subprocesses.
Require authenticated read access for this topic, one exact repository and
no `agent` filter. A filter is not authorization: only give the API-wide read
credential to runners trusted for that deployment's data.

Add `wakeups` as an explicit, standalone topic, not part of the omitted-topic
default or the [dashboard subscription](../../webapp/src/api/stream.ts).
Example live SSE frame:

```text
event: github.wakeup
data: {"v":1,"repo":"acme/demo","kind":"ci","pr":42,"head_sha":"0123456789abcdef0123456789abcdef01234567"}

```

Use `kind: discovery` for issue, comment, PR and review changes and `kind: ci`
for check and workflow completions. Optional `issue`, `pr` and `head_sha`
narrow the hint. Do not guess PRs from branch names. Both kinds can
wake idle Stage 1. Only `ci` matching the watched head SHA (and PR if supplied)
interrupts a Stage 5b CI wait. Ignore malformed, unknown-version, wrong-repo
or stale hints. A missing SHA cannot wake a SHA-specific wait.

* Race shutdown, the ordinary timer and one coalesced hint per wait. Shutdown wins. Never start a concurrent cycle, interrupt work in progress or shorten lock, retry or rate-limit sleeps. Stagger peers with jitter. Record each early poll attempt before I/O and permit at most one extra poll per configured wait interval, even on failure. Hints cannot postpone the normal deadline.
* Re-run normal Stage 1 selection, ownership, lease and capacity checks or refresh the current PR head and [ADR 0020](./0020-native-github-checks-api-and-unified-ci-gating.md) conditional Check Runs and Commit Status reads. Preserve self-exclusion, retry budgets, CI grace windows and `polling.ci_timeout_seconds` (default 1,800). Never treat a review as approval, parse comment commands from payloads or enable `check_run.requested_action` buttons on writer Apps.
* Hints have **no SSE `id`**, durable replay or runner `seq`. Keep `Last-Event-ID` and the default 1,000-event replay window unchanged for persisted telemetry. Use the existing bounded hub (default 1,024 entries) and 15-second heartbeats. On `stream.resync_required`, lag, disconnect, 45 seconds of silence or reconnect, coalesce a fresh GitHub poll subject to the same cooldown. Retry connections with jittered backoff capped at the normal discovery interval. Old servers rejecting the topic, failed auth or unavailable SSE must not block startup or polling.

### 5. Project facts and repair drift

Use the same `github_timeline_events` uniqueness key
`(repo, entity_type, entity_number, github_event_id)` and lifecycle calculator
for both paths. Use GitHub occurrence times, not receipt order. Preserve the
Backlog Issue exclusion and resolve PR links from existing runner events and
verified GitHub relationships, never coincident numbers or free text.

* `pull_request.closed`: record closure at `closed_at`. Only `merged: true` with `merged_at` records a merge. Reuse `snapshot:pr:{pr_number}:merged` on the linked issue with merger and merge SHA. An unmerged closure can reopen.
* `issues.labeled` and `issues.unlabeled`: project the label transition provisionally using the issue update timestamp and a delivery-scoped provisional ID. Webhooks lack the REST timeline event ID. On a complete timeline refresh replace provisional transitions covered by that fetch with canonical GitHub events atomically; do not collapse repeated label cycles by label name or timestamp. Apply the same rule to closure/reopen facts without stable IDs. Schedule a refresh for each entity with provisional facts, including closed PRs.
* `pull_request_review.submitted`: store a PR `reviewed` fact keyed by the GitHub review ID at `submitted_at`, with reviewer and state. Join it to linked lifecycles, not to the runner's approval count. Normalize REST review facts to the same key.

Recompute affected `issue_lifecycles` from ordered stored facts and runner
events, not by overwriting current state with the latest arrival. Reuse the
handoff checks and deterministic event IDs for `pr.merged_reconciled` and,
only with issue closure, `issue.completed_reconciled`. Publish `lifecycle.updated`
after persistence and synthetic telemetry only with its accepted canonical
`seq`. Missing links, ambiguous times or incomplete data trigger targeted
REST repair rather than invented milestones. A partial fetch or `304` must
not discard provisional facts; force a complete read when needed.

Keep `GitHubTimelineReconciler` configured for backfill. For repositories
with recent verified traffic and healthy processing, run the active pass
alongside the existing sweep (default 300 seconds, 3,600-second lookback)
instead of on every active tick. Always include active and handed-off work,
even if the issue itself has not changed. On startup, processing failure or
no accepted delivery for a sweep interval, restore the usual active cadence
(default 60 seconds). Quiet repositories may poll more often. After outages
extend backfill to the last successful sweep, paginating through the gap.
Keep conditional `ETag`/`If-None-Match` requests, 10-second connect and
30-second request timeouts, token eviction on `401` and rate-limit handling.
Never advance REST cursors from a delivery.

### 6. Local operation and rollback

Behind NAT, use polling without opening inbound ports. To inspect event shapes
in a disposable test repository, point the
[GitHub CLI forwarding extension](https://docs.github.com/en/webhooks/testing-and-troubleshooting-webhooks/using-the-github-cli-to-forward-webhooks-for-testing)
at a private local test collector:

```shell
gh extension install cli/gh-webhook
gh webhook forward --repo=acme/demo --events=issues,pull_request --url=http://127.0.0.1:9000/capture
```

This forwards repository or organization hooks, **not App deliveries**.
Use synthetic App fixtures signed with an isolated test secret for handler
tests, or a test App and HTTPS tunnel restricted to the webhook route for
end-to-end delivery. Never bypass HMAC or reuse production secrets.
To roll back, disable the App subscription, drain receipts, restore normal
reconciliation and disable the receiver and runner subscription. No runner
state, GitHub ownership or dashboard migration is required.

## Alternatives considered

* **Subscribe every writer:** multiplies deliveries and secret rotation by pool size. Writer-specific interactive actions remain a separate decision.
* **Poll faster:** works without ingress but increases idle GitHub requests for every agent and still delays human-merge visibility.
* **Replace polling with a durable command stream:** requires ordering, replay and cross-host coordination for correctness. GitHub can omit deliveries; a disconnected runner must still make progress.

## Consequences

Verified events can update dashboards and wake waiting runners before the
next poll. They do not guarantee sub-second response or eliminate runner
polling. A busy repository can cause extra reads; coalescing bounds them.
The receiver adds a public route, secret rotation and storage maintenance.
Use one API process for ingress and live subscribers: sharing PostgreSQL does
not share the in-process hub. Cross-replica fanout is deferred.

Before enabling the fast path, exercise concurrent redelivery and crash
recovery on both stores, invalid signatures and oversized bodies, reversed
label and merge arrivals followed by REST backfill, and disconnected or
lagging subscribers. The acceptance invariant is the same final lifecycle
and GitHub decisions as polling alone, without duplicate milestones.
