---
title: fabrica-telemetry
description: Where to change and test telemetry ingestion, reconciliation, analytics, HTTP and live updates
author: Tim Park
ms.date: 2026-12-19
ms.topic: reference
keywords:
  - rust
  - implementation
  - telemetry
  - ingestion
  - fleet
  - baselines
estimated_reading_time: 12
---

## Overview

Runner batches and GitHub evidence enter through ingestion and reconciliation.
Both persist events and projections through `TelemetryStore`. HTTP queries read the store;
the shared `TelemetryEventHub` publishes committed changes to Server-Sent Events (SSE) subscribers.

| Task                                       | Change here                                                                                                                 | Verify here                                                                                                          |
| ------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- |
| Batch validation, rejection warnings       | [Ingestion](./src/ingestion.rs), [HTTP counts](./src/http/ingest.rs)                                                        | [Ingestion](./src/ingestion/tests.rs), [HTTP](./src/http/tests.rs)                                                   |
| Merge identity across agents and KPIs      | [MergedPrKey and MergedPrs](./src/merges.rs)                                                                                | [Agents](./src/agents/tests.rs), [KPIs](./src/kpis/tests.rs)                                                         |
| Copilot usage aliases and measurement gaps | [Decoder](./src/copilot_usage.rs)                                                                                           | [Inline cases](./src/copilot_usage.rs), [cross-service agreement](./src/reconciler/tests.rs)                         |
| KPI cohorts                                | [Lifecycle selection](./src/lifecycle_queries.rs), [summary](./src/kpis/summary.rs), [throughput](./src/kpis/throughput.rs) | [KPIs](./src/kpis/tests.rs)                                                                                          |
| Live work and repository capacity          | [Capacity](./src/kpis/capacity.rs), [Fleet](./src/fleet.rs)                                                                 | [KPIs](./src/kpis/tests.rs), [inline Fleet tests](./src/fleet.rs)                                                    |
| Human merges and phase samples             | [Attribution](./src/kpis/attribution.rs), [phases](./src/kpis/phases.rs)                                                    | [KPIs](./src/kpis/tests.rs)                                                                                          |
| Active throughput                          | [Activity and merge window](./src/kpis/active.rs)                                                                           | [HTTP](./src/http/tests.rs), [store parity](../fabrica-telemetry-api/tests/store_conformance/active_throughput.rs)   |
| Sweep retry checkpoints                    | [Scheduling](./src/reconciler/polling.rs), [sweep](./src/reconciler/sweep.rs)                                               | [Partial sweeps](./src/reconciler/tests.rs), [restart](../fabrica-telemetry-api/tests/store_conformance/webhooks.rs) |
| Issue evidence and lifecycle writes        | [Reconciliation](./src/reconciler/issue.rs), [derivation](./src/reconciler/lifecycle.rs)                                    | [Reconciler](./src/reconciler/tests.rs)                                                                              |
| Webhook authentication and normalization   | [Receiver](./src/http/github_webhook.rs), [decoder](./src/webhook.rs)                                                       | [Receiver](./src/http/github_webhook/tests.rs), [payloads](./src/webhook/tests.rs)                                   |
| Escalation history and Fleet updates       | [Work query](./src/escalations.rs), [Fleet](./src/fleet.rs), [publication](./src/stream.rs)                                 | [Store conformance](../fabrica-telemetry-api/tests/store_conformance.rs), [SSE](./src/stream/tests.rs)               |
| Review wait pairing                        | [compute_reviews_effectiveness](./src/reviews.rs)                                                                           | [Claims and submissions](./src/reviews/tests.rs)                                                                     |
| HTTP routes and API schema                 | [Router](./src/http.rs), [adapters](#http-endpoints), [OpenAPI](./src/openapi.rs)                                           | [HTTP](./src/http/tests.rs), [API and schema freshness](../fabrica-telemetry-api/tests/api_integration.rs)           |
| SSE replay and resync                      | [Stream engine](./src/stream.rs), [request filters](./src/http/stream.rs)                                                   | [Replay](./src/stream/tests.rs), [end-to-end](../fabrica-telemetry-api/tests/api_integration.rs)                     |
| UI fallback, caching and headers           | [Asset handler](./src/ui.rs)                                                                                                | [Embedded UI](../fabrica-telemetry-api/tests/embedded_ui.rs)                                                         |

Before changing behavior, check the rules for [ingest warnings](#ingest-rejection-diagnostics),
[reconciliation](#reconciliation-and-retries), [escalation history](#work-level-escalations),
[SSE replay](#sse-reconnect-and-resync-semantics), [analytics](#analytical-query-strategy-and-performance-revisit-trigger) and [KPI cohorts](#kpi-cohorts).

## Public imports and composition

This Implementation library depends only on `fabrica-core` in the workspace.
Import `TelemetryStore`, `GitHubTimelineClient` and shared query DTOs from
[`fabrica_core::telemetry_api`](../fabrica-core/src/telemetry_api.rs).
The [binary composition root](../fabrica-telemetry-api/src/main.rs) selects SQLite or PostgreSQL,
injects the optional GitHub client and embedded `UiAssetSource`, and shares the hub.
Do not depend on sibling implementations, even in tests ([ADR 0012](../../docs/adrs/0012-rust-workspace-crate-architecture-and-testing.md)).

Prefer `fabrica_telemetry::<name>` for the [explicit root exports](./src/lib.rs).
Existing public module paths still work. Use these paths relative to `fabrica_telemetry`:

* **Server:** `build_telemetry_router`, `TelemetryServerConfig`, `TelemetryAuthConfig`, `RepoSyncStatusProvider`, `UiAssetSource` and `openapi_json`.
* **Writes and streaming:** `TelemetryIngestionService`, `GitHubTimelineReconciler`, `ReconcilerConfig` and `TelemetryEventHub`.
* **Snapshots and history:** `FleetLivenessService`, `query_escalations`, `AgentAnalyticsService` and `IssuesQueryService`.
* **Analytics:** `KpisQueryService`, `ReviewEffectivenessService`, `LocksHealthQueryService` and `BaselineProjectorService`.
* **Query types:** use root exports such as `KpisSummaryQuery`, but import `http::KpisThroughputQuery` and `kpis::active::ActiveThroughputQuery` from their modules. Active throughput result and bucket types also live in `kpis::active`.
* **GitHub deliveries:** `GitHubWebhookReceiver` handles HTTP. Use `http::WebhookOutcomeCounts` for its counters and `webhook::normalize_webhook` and `webhook::MalformedWebhook` for authenticated payloads.

## Private unit tests

Run `cargo test --locked -p fabrica-telemetry` from the workspace root. Append a module filter such as `reviews::tests` for one row above.
Tests use the private [in-memory store](./src/test_support.rs) and local fixtures. Only the `test-support` feature exports `fabrica_telemetry::InMemoryTelemetryStore` to consumers; the module stays private.

## Binary-hosted conformance and integration tests

The [API binary's dev-dependency](../fabrica-telemetry-api/Cargo.toml) enables that feature.
Run `cargo test --locked -p fabrica-telemetry-api --no-default-features --test store_conformance --test api_integration` for headless checks.
[Store conformance](../fabrica-telemetry-api/tests/store_conformance.rs) compares the reference store, SQLite and optionally PostgreSQL; [API integration](../fabrica-telemetry-api/tests/api_integration.rs) exercises the wired services.
See [storage setup](../../docs/development.md#change-telemetry-storage) for PostgreSQL.
The separate [embedded UI tests](../fabrica-telemetry-api/tests/embedded_ui.rs) need the default `embed-ui` feature and built assets to exercise UI serving.

## HTTP endpoints

Start at the route in [http.rs](./src/http.rs). Check [bearer-token policy](./src/http/auth.rs) and [typed extraction and JSON errors](./src/http/extract.rs).
Register the same handler and its schemas in [OpenAPI](./src/openapi.rs).
Follow the [API contract recipe](../../docs/development.md#change-a-telemetry-api-contract) to regenerate `openapi.json` before `schema.d.ts` and verify both.
Each adapter below groups its HTTP request types, `utoipa` declarations and calls to the service.

| Route under `/v1`                                              | Adapter                                                      | Service                                                                                    |
| -------------------------------------------------------------- | ------------------------------------------------------------ | ------------------------------------------------------------------------------------------ |
| `/health`, `/locks/health`                                     | [Health](./src/http/health.rs)                               | Storage schema and repo sync providers, [locks](./src/locks.rs)                            |
| `/ingest/events`, `/ingest/metrics`, `/ingest/ndjson`          | [Batch decoding and rejection windows](./src/http/ingest.rs) | [Ingestion](./src/ingestion.rs)                                                            |
| `/webhooks/github` (optional)                                  | [Signed raw body](./src/http/github_webhook.rs)              | [Webhook normalization](./src/webhook.rs)                                                  |
| `/fleet/agents`, `/agents`, `/agents/{agent}/activity`         | [Agents](./src/http/agents.rs)                               | [Fleet](./src/fleet.rs), [agent analytics](./src/agents.rs)                                |
| `/fleet/escalations`                                           | [Agents](./src/http/agents.rs)                               | [Outstanding Fleet handoffs](#work-level-escalations)                                      |
| `/issues`, `/issues/{issue_number}/timeline`                   | [Issues](./src/http/issues.rs)                               | [Issue queries](./src/issues.rs)                                                           |
| `/kpis/summary`, `/kpis/throughput`, `/kpis/active-throughput` | [KPIs](./src/http/kpis.rs)                                   | [KPI queries](./src/kpis.rs), [active throughput and its query type](./src/kpis/active.rs) |
| `/kpis/quality`                                                | [KPIs](./src/http/kpis.rs)                                   | [Post-merge quality](./src/kpis/quality.rs)                                                |
| `/kpis/conwip`                                                 | [KPIs](./src/http/kpis.rs)                                   | [Live capacity](./src/kpis/capacity.rs)                                                    |
| `/reviews/effectiveness`                                       | [Reviews](./src/http/reviews.rs)                             | [Review effectiveness](./src/reviews.rs)                                                   |
| `/baselines/commands`, `/baselines/ci`                         | [Baselines](./src/http/baselines.rs)                         | [Baseline queries](./src/baselines.rs)                                                     |
| `/stream/events`                                               | [SSE](./src/http/stream.rs)                                  | [Stream engine](./src/stream.rs)                                                           |

[Shared query helpers](./src/query.rs) trim optional filters, normalize cursors and check inclusive bounds without depending on Axum.
Services retain their own scope and validation rules. For example, inverted issue recency bounds produce `validation_error`, while the roster rejects them as `invalid_query`.
Active throughput and [post-merge quality](../../docs/operations.md#post-merge-quality) use half-open intervals and reject blank filters. The `wakeups` stream requires an exact repository and forbids even a blank agent filter.

### Issue pagination

`GET /v1/issues` orders by effective recency (`merged_at`, otherwise `closed_at`, otherwise `updated_at`) newest first, then repository ascending and issue number **descending**. The same timestamp determines the inclusive `from` and `to` bounds. There is no HTTP sort selector.

Pass the opaque `next_cursor` unchanged as `cursor` with the same filters until it is absent. Invalid cursors return `400`. All stores emit the same versioned base64url format. For the default `updated_desc` order, SQLite and memory still accept their earlier `timestamp|repo|issue_number` cursors, and PostgreSQL accepts its earlier unversioned base64url JSON. The next page uses the new format without a migration.

## Ingest rejection diagnostics

Ingestion accepts schema version 1 events, metrics and NDJSON. It scrubs secrets, limits event payloads to 64 KiB and projects issue participants.
For each `(repo, workflow, workflow_run_id)` in a batch, it serializes updates within the service and replays the full indexed history in timestamp and sequence order.
It atomically replaces visits, transitions and loop cycles without creating an issue lifecycle.
Read or replacement failures propagate. Retrying the batch repairs the projection even after restart; stored events still count as duplicates.

`POST /v1/ingest/{events,metrics,ndjson}` returns `200 OK` with `accepted`, `duplicates` and `rejected` for processed batches, including partially rejected ones.
Each server instance writes a `telemetry.ingest_rejected` JSON warning to stderr on the first rejection per endpoint, then at most once every 60 seconds.
If the stderr write fails, the server still returns the original ingest response.
The next eligible rejection includes suppressed counts; idle endpoints do not flush. NDJSON lines count only under `ndjson`.
The `reasons` object contains only nonzero counts for `deserialization`, `unsupported_schema_version`, `empty_required_field`, `non_finite_value`, `payload_too_large` or `store_rejected` (unattributed storage rejections). Warnings never include record contents or parser errors.

## Reconciliation and retries

Use one [reconciler](./src/reconciler.rs) per store. Its repository lock serializes REST passes and webhook projection, including PRs linked to multiple issues.
[Polling](./src/reconciler/polling.rs) schedules active work every 60 seconds and sweeps every 300 seconds by default.
Without an allowlist, discovery combines Fleet, lifecycle, participant and original PR escalation evidence, not just `list_known_repos`.
Discovery and active polling exhaust bounded lifecycle pages. A store error or empty or repeated continuation cursor aborts the pass before GitHub reads.

### Checkpoints and linked work

[Sweeps](./src/reconciler/sweep.rs) persist the initial one-hour lookback per repository before the first request.
Only a complete sweep (including a valid conditional `304` and any due active pass) advances the boundary to the sweep start minus 30 seconds.
List ETags live in memory. A failed sweep retries the same window even after restart.
Sweeps batch only returned non-backlog keys; direct reconciliation reads one issue. Both reuse stored evidence on `304`.

[Active polling](./src/reconciler/active.rs) includes participant-only work and merged issues awaiting closure.
Incomplete PR links have a separate in-memory retry budget: up to ten terminal issues per repository per pass, ten attempts each.
An authoritative write or Backlog exclusion clears the retry; exhaustion warns but does not prevent a later sweep.
PR snapshot ETags are per repository, issue and PR. New or restored links require full snapshots until the lifecycle records the matching PR and opening time.
Corrected blocker or merge evidence on an escalation PR refreshes linked terminal issues from stored timelines. Failed refreshes stay pending across `304` responses and recorded merges.
The separate [merge CI pass](../../docs/operations.md#default-branch-ci-evidence) revisits closed deliveries from a durable queue.
The same worker reconciles [maintainer-confirmed regressions](../../docs/operations.md#maintainer-confirmed-regressions) on an independent schedule, including corrections after CI polling ends.
It also checkpoints [default-branch reversal scans](../../docs/operations.md#seven-day-default-branch-reversals) independently of both CI and regression evidence.

### Evidence and publication order

[Issue reconciliation](./src/reconciler/issue.rs) persists evidence and publishes newly accepted [milestones](./src/reconciler/milestones.rs) with their stored sequences.
After human handoff a confirmed merge permits `pr.merged_reconciled`; only actual closure permits `issue.completed_reconciled`. They commit independently.
[Lifecycle derivation](./src/reconciler/lifecycle.rs) uses explicit evidence and time, not I/O. Corrected durations come from the current lifecycle, not rewritten stream records.

`replace_unit_topology_projection` commits the lifecycle, visits, transitions and loop cycles together per `(repo, workflow, issue_trace_id)`, even for empty replacements.
Only success advances issue snapshot and timeline ETags and publishes `lifecycle.updated`. Failure preserves the prior projection.
Fleet publication runs last, even after a partially committed pass.
First-pass, backward-loop and intra-phase retry time partition post-claim time without adding to the seven lead-time buckets.
GitHub-only issues retain pre-claim waits but do not enter topology distributions ([ADR 0017](../../docs/adrs/0017-workflow-topology-observability-and-longitudinal-progression.md)).

[Backfill](./src/reconciler/backfill.rs) replays stored traces and timelines or indexed runs without GitHub requests or a startup scan.
Each active tick processes up to `ReconcilerConfig.topology_backfill_limit` units (default 100, zero disables) within the allowlist or across all repositories.
The same page includes legacy issues with a positive rework total and three zero subtotals, even after topology is complete.
Each trace is replayed once for both tasks. A repair alone leaves completed topology and the original phase totals untouched.
If history is missing or the split no longer fits those totals, a durable marker suppresses retries and KPI fallback reads without discarding the historical total.
Empty projections count as processed. The cursor skips failures and wraps for retry; restart resumes at the first pending key.

### Webhook delivery and repair

The [optional receiver](../../docs/operations.md#optional-shared-app-webhook) defaults to `404`.
Set `TelemetryServerConfig.github_webhook` with a nonzero App ID, webhook secret, exact installation/repository mapping and the reconciler's `webhook_notify()` handle.
The receiver admits 32 concurrent requests with a nine-second budget through commit. It verifies HMAC-SHA256 over at most 1 MiB of unencoded JSON before [normalization](./src/webhook.rs).
Malformed or mismatched deliveries never echo input. Pings, unrelated actions and `fabrica/*` Check Runs produce no work.
Overload, timeout and commit failures return `503` and log `telemetry.webhook_failed` with a fixed reason.
Only a new receipt commit signals the worker and publishes a [live hint](#private-github-wakeups).

The [drainer](./src/reconciler/drain.rs) scans on startup, coalesced signals and active ticks, 32 eligible receipts at a time.
It records attempts before [projection](./src/reconciler/projection.rs) and completes only after persisting effects and repair targets.
Failures remain unhealthy until success and wait until the next active tick even during bursts or clock rollback.
Replay never emits wakeups or advances REST cursors. Healthy recent receipts can defer that repository's active poll to its sweep, never receipt or repair retries.
Configured webhook repositories join dynamic REST discovery, not the reverse ([ADR 0024](../../docs/adrs/0024-github-app-webhooks.md)).

Each active tick visits up to 32 durable repair targets within the REST allowlist, resuming after the last key.
Repairs bypass validators. A `304`, incomplete history or failed lifecycle write keeps the target pending.
Complete REST coverage atomically replaces earlier provisional facts but preserves simultaneous and later evidence.
Retire the target only after rebuilding affected lifecycles and checking for remaining provisional facts.
Only runner evidence or verified connections link PRs to issues. When simultaneous links conflict, polling and REST repair keep a deterministic PR number for display but do not join new PR evidence or emit synthetic milestones until the link is unambiguous.
Delayed linkage preserves one merge snapshot per linked issue. The central Backlog has no lifecycle, but complete reads still retire provisional transitions.

## Work-level escalations

Fleet snapshots and stream updates classify liveness at query time from heartbeat and stop evidence. [Runner revisions](../../docs/operations.md#verify-runner-revisions-in-fleet) and escalations are independent of liveness.

`GET /v1/fleet/agents`, agent activity `fleet_states` and SSE `fleet.updated` use the same `FleetAgentView`. For each `(repo, agent)`, `outstanding_escalation_count` counts distinct outstanding work items. The optional `escalation` selects the newest outstanding item, or the newest unknown or resolved item if none are outstanding. Equal trigger times prefer the lexically greatest `event_id`. No trigger means no summary and a zero count.

The summary reports `occurred_at`, `state`, known `resolved_at`, and the original issue, trace, PR, stage, `reason_code`, label, `assigned_to`, `diagnostic_comment` and `checks` when available. References contain identifiers, not diagnostic text or URLs. PR-only triggers stay PR-only. Current work, liveness, `last_error` and historical escalation metrics are independent.

`GET /v1/fleet/escalations?repo=octo/demo&agent=a%5Bbot%5D` uses Fleet read authorization and requires one nonblank `repo` and `agent` each. It returns `items` in descending `(occurred_at, event_id)` order, with no time window. Only confirmed outstanding work whose latest trigger belongs to that agent appears. A dual-target handoff counts once. `total` matches Fleet's outstanding count; `issue_count` counts items with an original issue number, not results from the separately filtered Issues view. Both counts cover the full scope on every page.

Use a positive `limit` (default 50, capped at 500). Pass the opaque `next_cursor` as `cursor` with the same scope until it is absent. Each page reads the current projection; restart from the first page after changes. Empty results return `200` with `items: []`. Invalid scope, limits or cursors, including cursors from a different scope, return `400`.

Migration `0008` seeds the indexed `fleet_escalations` projection. Ingestion and reconciliation update affected work in the evidence transaction. Fleet reads do not replay history or call GitHub. Changes to the selected summary or count publish a fresh Fleet view even without another heartbeat, including when the resolving actor differs from the triggering agent. After a projection reconnect, reload the scoped REST snapshot.

Overlapping ingestion and reconciliation compare each agent's committed summary and count with the last Fleet view broadcast for that repository and agent, including heartbeat updates. Until the first broadcast, the comparison uses the pre-write snapshot. The hub serializes the final reads and broadcast, not GitHub requests.

After storage and projection succeed, a Fleet read failure does not change the ingest counts. The hub retries only the failed repository's snapshot once under the same lock, without repeating writes or advancing the comparison baseline. Each failed attempt logs a `telemetry.fleet_publish_failed` JSON warning with the operation, attempt and action, never identifiers, record contents or store errors.

`query_escalations(store, repo, agent)` reads one repository's `escalation.triggered` events without a rolling cutoff. It batches runner completion events, issue lifecycles and GitHub timeline evidence for the original work numbers. It needs no process cache or live GitHub requests. The optional agent filter applies to the latest trigger **after** reconstructing each history, not to the current assignee or the actor who resolved it.

`GET /v1/issues?escalation=outstanding` selects tracked issues whose latest episode is confirmed outstanding. The service reconstructs histories without an agent or time cutoff, then intersects their `(repo, issue_number)` keys with the usual lifecycle filters **before** cursor pagination. `agent` and `role` still select issue participants, and `from` and `to` still bound lifecycle recency. Neither `status=escalated` nor a nonzero historical escalation count is equivalent to this filter. PR-only records never supply issue keys. Omit `escalation` for the normal list without reconstruction; other values return `400`.

The key is the repository and original issue, or the original PR when no issue was recorded. A dual post contributes one item with both numbers. Triggers with neither number cannot identify work. Keep the original agent, stage, time, reason, label and optional assignee. Only use recorded check identifiers and a diagnostic comment whose target matches an original number and kind. Never infer a link from current work.

The active reconciler discovers PRs directly from persisted triggers, even without a heartbeat or tracked issue. It conditionally polls each original PR timeline until a merge is recorded, storing labels, removals, closures, reopenings, merges and submitted reviews under the PR number. Reviews appear on linked issue timelines but never establish a link or count as runner approvals. A PR closure does not close a linked issue. Human wait spans cover the union of blocking intervals on both threads.

Replay triggers and evidence by occurrence time, then by lexically ascending event ID, never by ingest sequence. Only evidence ordered **after** a trigger and **before** the next trigger can resolve that episode. At the recurrence timestamp, a completion or blocker removal with a smaller ID belongs to the previous episode; a larger ID belongs to the recurrence. Earlier labels still establish the initial blocker state. `outstanding_count()` counts only the latest **outstanding** episode of each item, not historical events.

Count each runner ID once and each GitHub ID once per entity. For identical times and IDs, replay runner events first, then lifecycle evidence, then GitHub events by original entity (issues before PRs, then by number). Lifecycle milestones use `lifecycle:closed`, `lifecycle:merged` and `lifecycle:unknown` as synthetic IDs. A matching close or merge already recorded for the issue at that time keeps its event ID rather than replaying a second time from the lifecycle.

GitHub snapshots are fallback evidence. When a native transition has the same repository, occurrence time and issue number for `snapshot:issue:<n>:closed` or PR number for `snapshot:pr:<n>:merged`, replay only the native transition at its own ID. An issue-scoped merge snapshot still links the issue to the PR's native merge, even if the trigger named only the issue. Without a match, replay the snapshot at its own ID. Both records remain stored.

* **Outstanding:** A timeline `labeled` event confirms an active `needs-human` or `needs-clarification` blocker on either original thread. The runner can apply the label before emitting the trigger.
* **Resolved:** After the trigger, a verified issue completion or closure, matching PR merge, or closure of PR-only work resolves it, even if labels remain. Use dated lifecycle milestones, runner or reconciled completion events, and GitHub close or merge events. Alternatively, require explicit removal of the reported blocker on every original target with no other confirmed blocker left. Keep the first verified resolution time. Closing an unmerged PR alone does not complete its issue.
* **Unknown:** Missing confirmation, incomplete removals, contradictory lifecycle evidence or a subsequent reopening without fresh completion are not proof of either state. A trigger or `escalated` lifecycle alone does not prove a label is active. Elapsed time, reassignment, offline agents, reconnects and missing comments are not transitions.

## SSE Reconnect and Resync Semantics

`GET /v1/stream/events` defaults to `fleet,lifecycle,events` when `topics` is omitted or empty. These dashboard topics support `Last-Event-ID` reconnection with bounded `telemetry.event` replay (`--stream-replay-window`, default `1,000`):

* **Initial watermark seeding and resync head advancement:** On initial connections without `Last-Event-ID` (and on `invalid_last_event_id` resync frames), `spawn_sse_stream` queries `TelemetryStore::latest_event_seq()` (`0` when empty) to seed the connection's sequence watermark so idle `stream.heartbeat` frames and `seq: None` reconciler `lifecycle.updated` / `fleet.updated` frames carry an accurate SSE `id:` without replaying pre-connect `telemetry.event` rows on subsequent reconnects. Likewise, `replay_window_exceeded` and `stream_lagged` resync frames query `TelemetryStore::latest_event_seq()` to advance the SSE `id:` watermark and `replay_cutoff_seq` monotonically to the persisted store head (falling back to `latest_seen` or the pre-lag watermark on store error) while preserving the client's original or pre-lag sequence in the JSON `last_event_id` payload.
* **`topics=events` only:** Replays missed persisted `telemetry.event` frames within the replay window without emitting `stream.resync_required`, suppressing duplicate live broadcasts at or below `replay_cutoff_seq`.
* **`fleet` or `lifecycle` subscribed (alone or combined with `events`):** Because `fleet.updated` and `lifecycle.updated` are live projection notifications (including `GitHubTimelineReconciler` updates carrying `seq: None` without a corresponding `telemetry_events` row), any valid `Last-Event-ID` reconnect within the replay window replays any subscribed `telemetry.event` frames up to `max_seq` and then emits `stream.resync_required` (`reason: "projection_topic_reconnect"`, `last_event_id: <after_seq>`, `id: <max_seq>`) so clients refresh their REST projections without silently missing state changes across short disconnects.
* **`fleet_publish_failed`:** If the retry also fails, matching Fleet subscribers must refresh their scoped REST snapshot. The hub scopes the signal to affected agents, or the whole repository if it cannot read the escalation changes. Other topics and repositories continue normally. The next successful watch republishes affected views even if they match the previous broadcast, because a REST refresh may have shown an intermediate state.
* **Canonical `stream.resync_required` reasons:** `invalid_last_event_id`, `replay_window_exceeded`, `replay_store_error`, `stream_lagged`, `projection_topic_reconnect`, and `fleet_publish_failed`.

### Private GitHub wakeups

The [standalone `wakeups` topic](../../docs/operations.md#private-repository-wakeups) carries only the [ADR 0024](../../docs/adrs/0024-github-app-webhooks.md) `GitHubWakeup` hint. Call `TelemetryEventHub::publish_wakeup` with the normalized hint **only after a new receipt commits**, never on duplicate or rollback. Publishing does not wait for subscribers or create a telemetry record.

Each subscribed repository has a bounded broadcast channel in the same process (default 1,024 entries), released when its last listener disconnects. A burst cannot evict dashboard events or cause another repository to lag. Connections start at the live tail, ignore `Last-Event-ID` and never consult the replay store. Neither `github.wakeup` nor the 15-second heartbeat carries a sequence or SSE `id`. On lag, `stream.resync_required` reports `stream_lagged` with `replay_window: 0`; refresh from GitHub rather than replaying hints.

## Delivery costs

`TelemetryStore::delivery_costs` is a backend read for [ADR 0032](../../docs/adrs/0032-delivery-efficiency-analytics.md), not a new HTTP route. It selects distinct `feature_delivery` PRs by repository and `merged_at` in UTC `[from, to)`, including reconciled human merges. An optional author filter selects `owner_agent`, not the merger or reviewer. It keeps all participants' costs. The existing period spend and credits-per-merge KPIs still use the activity window.

The read includes calls through merge, even before `from`. A PR number must match the delivered PR; earlier calls without a PR number use its unique issue trace. Follow-up and decomposition are excluded. The store deduplicates event IDs. Within a run, the calculation pairs `copilot.invoked` and `copilot.completed` by session and counts a replay once. Legacy completions without a session use their event ID. Conflicting records, unmatched starts and absent or invalid credits leave a call unpriced. Neither duration nor lifecycle or visit credit totals fill missing usage.

* `measured_credits / measured` uses only deliveries with at least one invocation and all observed calls priced. An explicit zero counts. No measured deliveries means no mean. Compare `measured` with `delivered` and `priced` with `invocations`. Known spend from incomplete changes stays in `partial_credits`. Missing PR links, ambiguous ownership, untracked or pending history and absent calls have separate counts.
* `groups` partitions measured credits by invocation. The stored stage visit owns the charge: a local retry inside a backward cycle counts once as rework, while an initial retry is separate. An unmatched visit leaves cost unattributed. `rework_share` uses only fully attributed deliveries for both numerator and denominator and is undefined for zero attributed credits.
* Each snapshot includes the scope and runner event sequence watermark. Reads reject windows longer than 90 days. Above 10,000 lifecycle rows or 100,000 combined invocation and visit rows, the snapshot reports the rows read including the overflow probe and withholds `totals`. Narrow the scope rather than extrapolating. Rerun after reconciliation or late usage to refresh an earlier merge cohort.

### Activity spend

`TelemetryStore::activity_spend` answers a different [ADR 0032](../../docs/adrs/0032-delivery-efficiency-analytics.md) question: where did the credits spent during this period go? It selects `feature_delivery` calls by `copilot.completed` time in UTC `[from, to)`, optionally filtering by repository, executing agent and recorded model. A start without a completion has no activity charge time. Repeating the read after reconciliation can change a call's class, not its original period. **Do not add these credits to merge-cohort costs.**

Each invocation belongs to one class:

* `PostMerge`: linked work strictly after merge, including follow-up. A call at the merge instant belongs to `Delivered`.
* `Abandoned`: a confirmed `not_planned` issue close matching the closed lifecycle, or a closed, unmerged PR without a reopening or ongoing lifecycle. A materialized replacement parent is not a cancellation.
* `Unsuccessful`: a terminal Copilot failure or cancellation not recovered into delivery. Failed checks alone do not qualify.
* `Delivered`: linked calls through merge, including failed attempts that contributed to the later delivery.
* `Pending`: open work, including escalations and human handoffs. Inactivity never implies abandonment.
* `Unknown`: missing, ambiguous or contradictory links or outcomes, including a close alone without a known disposition.

`classes` and `groups` (class, stage, model and agent) each partition `period`. Each reports invocations, missing usage and measured credits. Explicit zero is measured. A class's share uses measured period credits and is undefined when that denominator is zero. Unknown stage and model stay in the breakdown.

Compare `recorded` with the operational KPI only for the same scope and completion times. The KPI uses an inclusive end, can include other workflows and can fall back to lifecycle totals. This read never uses that fallback. `recorded` counts stored completion events before session deduplication. `period` counts one call per repository, agent, run and session (event ID for legacy calls), with conflicting replays counted once as unpriced. Neither missing nor invalid usage is estimated.

The snapshot includes the query and event watermark. Narrow the query if `totals` is absent: reads allow at most 90 days, 10,000 lookup keys or lifecycle rows and 100,000 combined evidence rows, including the calls examined before model filtering. Counts include the overflow probe.

## Original requirement costs

`TelemetryStore::requirement_costs` measures one original issue per repository, not one PR per child. This internal read uses the [ADR 0032](../../docs/adrs/0032-delivery-efficiency-analytics.md) requirement clock. It does not change the delivery or period-spend KPIs. Use one repository or all authorized repositories and a UTC `[from, to)` window of at most 90 days. An author filter is an error: the last child's author does not own the family.

Supply independently verified `(repo, issue)` singletons in `verified_unsplit` and any verified native `(repo, child, parent)` links in `native_parents`. The stores do not fetch GitHub data or infer independence from a missing link. The runner checks the proposal and human permissions before emitting `decomposition.approved` and `decomposition.materialized`. The read matches these receipts by parent trace, agent and proposal ID. Matching native links add no members; native links alone, prerequisites, downstream rewrites, previews and issue mentions cannot establish a split. Native links are optional on installations without Sub-issues.

* Replace a superseded parent with its required children, recursively. A retained parent also needs its own merged PR. `completed_at` uses the latest required merge, never administrative closure. `pending` and `ambiguous` identify unresolved groups as of the cutoff without assigning a completion date. Conflicting parents, cycles, rejected lineage and nonunique PR ownership are ambiguous.
* Count each member's calls through its own merge, plus shared readiness and the approved proposal's draft, revisions and critique once. Planning calls must match the parent, agent and run between `decomposition.started` and `decomposition.proposed`. For example, if four children merge in April and the fifth in May, five changes costing 25 credits each plus three for planning and one for critique yield one May requirement costing 129 credits.
* `credits_per_requirement()` divides `measured_credits` by `measured` cost-complete roots. `coverage()` divides that sample by `completed`. Both return `None` without a denominator. Compare `measured_members` with `required_members` and `priced` with `invocations`. A missing plan history, untracked member, unmatched start or conflicting usage leaves the completed root in `unpriced` and known costs in `partial_credits`, not in the mean.
* The same snapshot includes the event watermark, expanded issue count and evidence row count. Split history before `to` and pre-window members count against the limits of 10,000 issues and 100,000 lineage and invocation rows. Overflow withholds `totals`. Narrow the scope or rerun after reconciliation or late evidence.

## Analytical Query Strategy and Performance Revisit Trigger

Analytical services aggregate filtered store reads in memory rather than duplicating aggregation SQL in SQLite and PostgreSQL.
Use event-name, time and work-item filters and batch lifecycle lookups. Analytics and reconciliation exhaust bounded pages; store errors and empty or repeated continuation cursors fail the query instead of returning partial totals.
**Performance revisit trigger:** Consider SQL pushdown for hot aggregations if p95 query latency becomes a bottleneck on large PostgreSQL deployments.

### Usage and issue history

Agent analytics, KPI summaries, issue stage breakdowns and lifecycle reconciliation share [copilot_usage::decode](./src/copilot_usage.rs) for stored `copilot.completed` usage.
The decoder and delivery costs share [CopilotUsage::event_credits](../fabrica-core/src/telemetry.rs) for credit aliases and validation.
Only an absent `ai_credits` key permits legacy `credits`. Credits must be finite and non-negative.
Input and output tokens are independent unsigned integers. Each measurement preserves explicit zero separately from missing or invalid data.
Services own event selection and presentation. KPI spend falls back to merged lifecycle totals only when the window contains no matching completions.

[Issue timelines](./src/issues.rs) group invocations by stage, model, reasoning effort and context tier.
Missing and null settings group together, separately from explicit `default` and `none`.
Each total has its own measurement count; older responses without counts have unknown coverage.
`post_escalation_requeue_ms` is a subset of `summary.unattributed_gap_ms`, defaults to zero without evidence and is not persisted on lifecycles.

[Stage 7 follow-ups](./src/followups.rs) prefer measured completions, breaking ties by timestamp and event ID.
The timeline reuses its trace. The summary uses scoped reads and lifecycle ownership, batching missing parents on agent slices rather than fetching individual traces.
See [outcomes and rates](../../docs/operations.md#inspecting-stage-7-follow-ups).

### KPI cohorts

Agent analytics and KPI summaries use [shared lifecycle queries](./src/lifecycle_queries.rs).
The store selects merged rows by repository, optional author and inclusive effective recency (`merged_at`, then `closed_at`, then `updated_at`).
Selected traces retain their full history for merge attribution and phase reconstruction. Reconciled follow-ups use the completion window.

* [Summary](./src/kpis/summary.rs) combines scoped events and merged lifecycles. [Merge identity](./src/merges.rs) prefers repository and issue, then repository and PR, then event ID. In-scope links absorb PR-only duplicates without collapsing distinct issues. Unmatched PRs still count.
* [Throughput](./src/kpis/throughput.rs) uses merged lifecycle projections only, optionally filtered by workflow. The core calculator clips and zero-fills up to 366 UTC hour, day or week buckets, marks partial boundaries and uses elapsed window time for rates.
* [Attribution](./src/kpis/attribution.rs) treats handoffs as human merges. Otherwise a non-bot merger distinct from the owner counts as human unless a runner emitted `pr.merged` for the issue, PR or trace, even outside the author or time slice. This extra evidence never adds merges. Reconciled events supply separate human evidence for the summary.
* [Active throughput](./src/kpis/active.rs) uses a [separate activity clock](../../docs/operations.md#active-throughput). One bounded read supplies clipped UTC buckets, trailing ratios and revision-bound contributor pages.
* [Live capacity](./src/kpis/capacity.rs) selects `in_progress`, `awaiting_review`, `awaiting_human_merge` and `escalated` without a time cutoff. `active_work` and `active_conwip` respect the author filter. Repository capacity ignores it, uses liveness-aware Fleet caps and reuses the same live rows when no author is selected.
  * `GET /v1/kpis/conwip` returns the summary's `conwip_capacity` object directly for one `?repo=owner/name` or all repositories when omitted. It reads only live lifecycles and Fleet state, skipping event history and phase calculations.
* [Phase samples](./src/kpis/phases.rs) measure lead and cycle time independently. The seven wall-clock distributions require post-claim telemetry. Split first-pass and rework time per merge. Recompute legacy subtotals only while backfill is pending. For unrecoverable splits, preserve raw phases and report zero attributable rework to avoid double-counting.

`phase_breakdown.copilot_llm_ms` and `local_checks_ms` are non-additive diagnostics.
Each sums measured completions across all passes per tracked merge, including rework and execution before the reporting window.
Missing measurements are omitted independently, not counted as zero.

### Review wait pairing

[Review effectiveness](./src/reviews.rs) pairs claims and submissions in `(timestamp, seq)` order.
Each submission consumes the newest eligible wait for that work item and reviewer, even when the submission falls outside the report.
Retries supersede abandoned claims. Without a matching wait, use `review_queue_wait_ms`, then `queue_wait_ms` on the submission.
The [core helper](../fabrica-core/src/telemetry_api.rs) `peer_review_claim_wait_ms` excludes Tier 1 reclaims, so they cannot replace a pending peer wait.
