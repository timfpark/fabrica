---
title: fabrica-telemetry
description: Implementation crate providing idempotent telemetry ingestion, live fleet liveness projection, and rolling execution baseline projection
author: Tim Park
ms.date: 2026-12-11
ms.topic: reference
keywords:
  - rust
  - implementation
  - telemetry
  - ingestion
  - fleet
  - baselines
estimated_reading_time: 1
---

## Overview

* **Crate kind:** Implementation (library only)
* **Workspace dependencies:** `fabrica-core`

`fabrica-telemetry` owns Fabrica's storage-agnostic telemetry ingestion and projection services per [ADR 0007](../../docs/adrs/0007-telemetry-database-state-ledger-and-outbox.md), programmed strictly against `fabrica-core::TelemetryStore` with zero database driver dependencies:

* `ingestion`: Idempotent event batch (`LogRecord`), metric batch (`MetricRecord`), and raw NDJSON line ingestion enforcing 64 KiB payload bounds, `telemetry_schema_version == 1`, defensive pattern-based secret scrubbing, and `issue_participants` (`author`/`reviewer`) projection.
  * For workflow runs, ingestion rebuilds topology once per `(repo, workflow, workflow_run_id)` from the complete indexed history, ordered by timestamp and stored sequence. It serializes updates per run within the service and atomically replaces visits, transitions and loop cycles without writing an issue lifecycle. Read or replacement errors surface to the caller. Retrying the same batch repairs the projection even after a restart, while already stored events still count as duplicates.
* `webhook`: [ADR 0024](../../docs/adrs/0024-github-app-webhooks.md) `normalize_webhook` decodes an already authenticated GitHub App delivery. It rejects malformed or mismatched event shapes without echoing input. Pings, unrelated actions and `fabrica/*` Check Runs return no work.
  * Issue, comment, PR and review changes hint at discovery. Completed Check Runs, Check Suites and workflow runs hint at CI. An ambiguous PR list leaves the PR unset. Only GitHub timestamps and explicit identifiers supply timeline evidence.
  * The [HTTP receiver](./src/http/github_webhook.rs) is separate from normalization. Set `TelemetryServerConfig.github_webhook` to a shared `GitHubWebhookReceiver` to mount `POST /v1/webhooks/github`. It requires a nonzero App ID, a webhook `SecretString`, a nonempty map from `(installation ID, repository ID)` to exact `owner/name`, and the drainer's `Arc<Notify>`. The default is no route (`404`).
  * The receiver admits up to 32 concurrent requests with a nine-second budget including body collection and commit. It verifies HMAC-SHA256 over at most 1 MiB of unencoded JSON before decoding. Only a new `TelemetryStore::insert_webhook` commit triggers `notify_one` and a live hint, without waiting for either consumer. The drainer must scan pending receipts because notifications coalesce.
  * `GitHubTimelineReconciler::with_webhook_receiver` includes configured repositories in dynamic REST discovery (never the reverse) and reports `outcome_counts()` as private `telemetry.webhook_outcomes` totals on active ticks. Overload, timeout and commit failures return `503` and emit `telemetry.webhook_failed` with a fixed reason, not request or storage details.
* `fleet`: Deterministic `agent_fleet_state` snapshot projection from `runner.heartbeat` and `runner.stopped` events plus query-time liveness classification (`active`, `idle`, `stale`, `offline`, `unmonitored`) with optional `repo` and `agent` filtering.
  * Snapshot and stream views expose [runner revision evidence](../../docs/operations.md#verify-runner-revisions-in-fleet) separately from liveness. Both use the same query-time freshness rules.
* `escalations`: Shared [work-level escalation query](#work-level-escalations) for Fleet and Issues, independent of liveness and windowed KPI counts.
* `agents`: Cross-repo and single-repo agent analytical query service (`GET /v1/agents` roster and `GET /v1/agents/{agent}/activity` drill-down with rolled-up liveness, per-repo and aggregate metrics, participated issues joined with `issue_lifecycles`, and cursor-paginated event feeds).
* `baselines`: Deterministic `execution_baselines` projection from `command.completed`, `ci.check.completed`, and `ci.run.completed` events plus rolling command and CI baseline queries.
* `reconciler`: `GitHubTimelineReconciler` reads GitHub through `GitHubTimelineClient` (default 60s active/handoff poll, 300s sweep) and deduplicates milestones in `github_timeline_events` through `TelemetryStore`.
  * The [facade](./src/reconciler.rs) owns configuration, shared state and conditional timeline reads. [Polling](./src/reconciler/polling.rs) discovers repositories and schedules [active work and linked PR refreshes](./src/reconciler/active.rs) and [checkpointed sweeps](./src/reconciler/sweep.rs).
  * [Single-issue reconciliation](./src/reconciler/issue.rs) reads and persists evidence, publishes accepted milestones, then commits the lifecycle and topology. Fleet publication runs last, including when a later step failed after an earlier write committed.
  * [Lifecycle derivation](./src/reconciler/lifecycle.rs) takes `IssueEvidence` and an explicit time, using the core timeline calculator and shared usage decoder. [Milestone construction](./src/reconciler/milestones.rs) builds snapshot events and human-merge records. Neither module reads the store, GitHub or the clock.
  * A separate [merge CI pass](../../docs/operations.md#default-branch-ci-evidence) revisits closed deliveries from the persisted queue. `TelemetryStore::merge_ci` reads one normalized snapshot by repo and PR without contacting GitHub.
  * Live reconciliation uses one [ADR 0017](../../docs/adrs/0017-workflow-topology-observability-and-longitudinal-progression.md) timeline breakdown for the lifecycle, stage visits, transitions and loop cycles. `replace_unit_topology_projection` commits them together for `(repo, workflow, issue_trace_id)`, replacing stale rows even when the new projection is empty. GitHub-only issues retain pre-claim waits but have `has_runner_telemetry = false` and do not enter topology distributions.
  * First-pass, backward-loop and intra-phase retry durations partition post-claim time without adding to the seven lead-time buckets. Only a committed replacement publishes `lifecycle.updated` and advances the issue's snapshot and timeline ETags. A failed write leaves the previous lifecycle and topology intact for retry.
  * Each active tick processes up to `ReconcilerConfig.topology_backfill_limit` historical units (default 100, zero disables) across the repository allowlist, or all repositories when unset. The worker replays stored issue traces and timelines or indexed workflow runs without GitHub requests or a startup scan. It preserves existing lifecycle fields outside topology, including rework. Empty projections count as processed. Failed units remain pending while a cursor advances past them and wraps for retry. Restart resumes from the first pending key.
  * Without an allowlist, discovery combines fleet, lifecycle, participant and original PR escalation evidence. `list_known_repos` covers different sources. Discovery and active polling follow bounded lifecycle pages until the cursor is exhausted. A store error or an empty or repeated cursor aborts the pass before polling GitHub.
  * Active polling includes participant-only work and merged issues awaiting closure. It skips GitHub reads for closed issues and completed merges unless a timeline read reported incomplete PR linkage. Direct reconciliation reads one `(repo, issue_number)` key. Sweeps batch only the returned non-backlog keys. Both reuse stored evidence on `304 Not Modified`.
  * `run_until_shutdown` drains committed deliveries on startup, on coalesced signals from `webhook_notify()` (pass this handle to the receiver), and at the active interval. It reads 32 eligible receipts at a time, records each attempt before `project_webhook`, and completes only after persisting effects and repair targets. A failed receipt waits for the next active tick even during a burst. The retry cutoff advances past prior attempts even if the wall clock moves backward. Replay never sends a wakeup or advances REST cursors. `webhook_status(repo)` exposes the latest observed receipt time and keeps each failed delivery unhealthy until it succeeds.
  * Use one reconciler per store. Its repository lock serializes projection with REST passes, including batched lifecycle reads and PRs linked to multiple issues. Each active tick also visits up to 32 durable repair targets across repositories, respecting the REST allowlist even for closed PRs and terminal issues. The scan resumes after the last key so failures cannot monopolize it.
  * Targeted repairs bypass cached validators. A `304`, incomplete history or failed lifecycle write leaves the repair discoverable. Complete REST coverage replaces earlier provisional facts atomically, preserving simultaneous and later evidence. Only after rebuilding affected lifecycles and checking for remaining provisional facts does the worker retire the target.
  * Both paths replay stored events by occurrence time and stable identity. A PR can affect multiple issues, but only through runner evidence or verified connections. Conflicting simultaneous links defer projection to a complete REST repair, which uses the same tie-break as polling. The central Backlog has no lifecycle, but complete timeline reads still retire provisional transitions recorded before exclusion. A PR merge snapshot survives delayed linkage and appears once per linked issue. Reviews use GitHub review IDs, not runner approvals.
  * After a human handoff, a confirmed merge emits `pr.merged_reconciled`; only an actual issue closure permits `issue.completed_reconciled`. These events commit independently and the hub publishes each newly accepted record with its persisted sequence. The issue timeline displays corrected durations from the current lifecycle without rewriting earlier stream records.
  * When an escalation PR gains or corrects blocker or merge evidence, the poll rebuilds linked terminal issues from stored timelines without waiting for an issue update. It publishes changed lifecycles only after persistence. Failed refreshes remain pending in memory across polls, including `304` responses and recorded PR merges.
  * The reconciler tracks incomplete linkage in memory independently of REST ETags and sweep checkpoints. Each active pass retries up to 10 terminal issues per repository, at most 10 times per issue. Persisting an authoritative result or excluding a backlog issue clears the retry. Exhaustion logs a warning; a later sweep can still reconcile an updated issue.
  * PR snapshot ETags are scoped to each repository, issue and PR. New or restored links fetch the full snapshot. Unchanged links use conditional requests once the lifecycle records the matching PR and its opening time.
  * [REST recovery](../../docs/operations.md#optional-shared-app-webhook) coalesces active and sweep deadlines. After startup, healthy recent receipts defer only that repository's active/handoff pass to its sweep. Silence for a sweep interval or failure restores ordinary polling. Receipt and repair retries retain the active interval.
  * Each repository pins its first 3,600-second lookback in the store. Only a complete sweep (including a conditional `304` and any due active pass) advances the boundary to the sweep start minus 30 seconds. List ETags stay in memory. Failed sweeps retry the same window, even across restarts. Private diagnostics report queue age, projection lag, failures and the last complete REST sync.
* `issues`: Read-only query service for `GET /v1/issues` (single-repo, all-repo, single or comma-separated multi-status filtering, agent/role slicing, time-range, and cursor pagination) and `GET /v1/issues/{issue_number}/timeline` (joining runner events, GitHub milestones, `decompose_issue_timeline` phase spans, transitions, loop cycles, and per-`(stage, model, reasoning_effort, context_tier)` breakdowns). Missing and null settings group together, separately from explicit values such as `default` and `none`.
  * Each group reports how many invocations contributed to the credits, input tokens and output tokens totals independently. Explicit zeros count as measured; missing, null and invalid values do not. Older responses without measurement counts have unknown coverage.
  * The timeline reports `post_escalation_requeue_ms` as a subset of `summary.unattributed_gap_ms`. It defaults to zero without evidence and is not persisted on issue lifecycles.
* `followups`: Projects [Stage 7 outcomes and rates](../../docs/operations.md#inspecting-stage-7-follow-ups) for the issue timeline and KPI summary. Both prefer measured runner completions over weaker evidence, breaking ties by timestamp and event ID. The timeline reuses its trace; the summary uses scoped event reads and existing lifecycle ownership, without fetching individual traces for follow-ups.
* `test_support`: Test-only `InMemoryTelemetryStore` reference implementation of ADR 0017 atomic unit replacement, indexed workflow-run events, bounded backfill discovery, and scoped projection queries. The `test-support` feature exports the store for binary-hosted conformance tests.
  * ADR 0024 receipt operations use separate pending deliveries and completed keys to model duplicate suppression, attempt tracking, payload purge and retention without a database.
* `kpis`: `KpisQueryService` exposes read-only Factory Metrics queries. Its private modules separate the reporting window from live state (ADR 0018).
  * `summary` coordinates `GET /v1/kpis/summary`. It combines scoped events and author-selected merged lifecycles using `merges` identity rules, retaining unmatched PR-only merges. It reports follow-ups, escalations, backlog anomalies and spend per merge, using lifecycle usage only when no Copilot completions were selected.
  * `throughput` builds `GET /v1/kpis/throughput` from merged lifecycle projections only, optionally filtered by workflow. The core calculator clips and zero-fills UTC hour, day or week buckets (366 maximum), marks partial boundaries and computes elapsed-window rates.
  * `attribution` classifies both lifecycle projections. Handoffs take precedence. Otherwise a non-bot merger distinct from the owner counts as human unless a runner emitted `pr.merged` for the issue, PR or trace, even outside the author or time slice. Reconciled events provide separate human evidence for the summary.
  * `capacity` computes live active work and CONWIP without time bounds. Repository capacity ignores the agent filter and uses liveness-aware fleet caps.
  * `phases` samples lead and cycle times independently, restricting the seven wall-clock distributions to merges with post-claim telemetry. It splits first-pass and rework time per merge. When legacy rework lacks subtotals, it recomputes from the timeline or preserves the raw phases and zeros unattributable rework to avoid double-counting.
  * `phase_breakdown.copilot_llm_ms` and `local_checks_ms` are non-additive diagnostics. Each sums measured completions across all passes (including rework) per tracked merge, even when execution predates the reporting window. Missing measurements are omitted independently, not counted as zero.
  * `kpis::active` serves [GET /v1/kpis/active-throughput](../../docs/operations.md#active-throughput) independently of the legacy lifecycle clock. It computes clipped UTC buckets, trailing ratios and revision-bound contributor pages from one bounded read.
* `locks`: Read-only analytical query service for `GET /v1/locks/health` (acquisitions, contention events/rate, stale lock deletions, acquire exhaustion counts, conflict retries, and `lock_wait_ms`/`lock_hold_ms` distributions) across single-repo and all-repo scopes.
* `reviews`: Read-only analytical query service for `GET /v1/reviews/effectiveness` aggregating peer review findings, dispositions (`fixed`, `disputed`, `deferred`), first-pass approval rate, mean rework rounds, and `review_queue_wait_ms` distributions grouped by `(author_model, reviewer_model)`.
* `http`: [Router, shared state and public imports](./src/http.rs), [bearer-token policy](./src/http/auth.rs) and [typed extractors and JSON errors](./src/http/extract.rs). See [HTTP endpoints](#http-endpoints).
* `ui`: Embedded web UI static asset and SPA fallback handler (`UiAssetSource`) enforcing immutable `/assets/*` caching, `no-cache` SPA fallback preserving percent-encoded `[bot]` and dotted routes, missing-asset / static-extension 404s, `/v1/*` JSON 404 isolation, and ADR 0008 security headers.
* `stream`: Lightweight in-process `TelemetryEventHub` broadcast channel and Server-Sent Events (SSE) stream engine supporting topic (`fleet`, `lifecycle`, `events`), `repo`, and `agent` filtering, race-free bounded `Last-Event-ID` replay, [snapshot recovery](#sse-reconnect-and-resync-semantics), and periodic `stream.heartbeat` keep-alives.
* `openapi`: Deterministic OpenAPI 3.1.0 specification builder (`utoipa`) covering the shipped `/v1/*` routes and SSE component schemas per ADR 0009.

## HTTP endpoints

Start at the route in [http.rs](./src/http.rs). The same handler name appears in [OpenAPI registration](./src/openapi.rs).
Each adapter below groups its HTTP request types, `utoipa` declarations and calls to the service.

| Route under `/v1`                                              | Adapter                                                      | Service                                                                                    |
| -------------------------------------------------------------- | ------------------------------------------------------------ | ------------------------------------------------------------------------------------------ |
| `/health`, `/locks/health`                                     | [Health](./src/http/health.rs)                               | Storage schema and repo sync providers, [locks](./src/locks.rs)                            |
| `/ingest/events`, `/ingest/metrics`, `/ingest/ndjson`          | [Batch decoding and rejection windows](./src/http/ingest.rs) | [Ingestion](./src/ingestion.rs)                                                            |
| `/webhooks/github` (optional)                                  | [Signed raw body](./src/http/github_webhook.rs)              | [Webhook normalization](./src/webhook.rs)                                                  |
| `/fleet/agents`, `/agents`, `/agents/{agent}/activity`         | [Agents](./src/http/agents.rs)                               | [Fleet](./src/fleet.rs), [agent analytics](./src/agents.rs)                                |
| `/issues`, `/issues/{issue_number}/timeline`                   | [Issues](./src/http/issues.rs)                               | [Issue queries](./src/issues.rs)                                                           |
| `/kpis/summary`, `/kpis/throughput`, `/kpis/active-throughput` | [KPIs](./src/http/kpis.rs)                                   | [KPI queries](./src/kpis.rs), [active throughput and its query type](./src/kpis/active.rs) |
| `/reviews/effectiveness`                                       | [Reviews](./src/http/reviews.rs)                             | [Review effectiveness](./src/reviews.rs)                                                   |
| `/baselines/commands`, `/baselines/ci`                         | [Baselines](./src/http/baselines.rs)                         | [Baseline queries](./src/baselines.rs)                                                     |
| `/stream/events`                                               | [SSE](./src/http/stream.rs)                                  | [Stream engine](./src/stream.rs)                                                           |

[Shared query helpers](./src/query.rs) trim optional filters, normalize cursors and check inclusive bounds without depending on Axum.
Services retain their own scope and validation rules. For example, inverted issue recency bounds produce `validation_error`, while the roster rejects them as `invalid_query`.
Active throughput uses a half-open interval and rejects blank filters. The `wakeups` stream requires an exact repository and forbids even a blank agent filter.

## Private unit tests

The [HTTP](./src/http/tests.rs), [KPI](./src/kpis/tests.rs), [agent](./src/agents/tests.rs), [review](./src/reviews/tests.rs), [ingestion](./src/ingestion/tests.rs), [reconciliation](./src/reconciler/tests.rs) and [SSE](./src/stream/tests.rs) tests are private child modules of their respective services. They share the [in-memory telemetry store](./src/test_support.rs) and keep service-specific fixtures local.

## Ingest rejection diagnostics

`POST /v1/ingest/{events,metrics,ndjson}` returns `200 OK` with `accepted`, `duplicates` and `rejected` for processed batches, including partially rejected ones.
Each server instance writes a `telemetry.ingest_rejected` JSON warning to stderr on the first rejection per endpoint, then at most once every 60 seconds.
If the stderr write fails, the server still returns the original ingest response.
The next eligible rejection includes suppressed counts; idle endpoints do not flush. NDJSON lines count only under `ndjson`.
The `reasons` object contains only nonzero counts for `deserialization`, `unsupported_schema_version`, `empty_required_field`, `non_finite_value`, `payload_too_large` or `store_rejected` (unattributed storage rejections). Warnings never include record contents or parser errors.

## Work-level escalations

`GET /v1/fleet/agents`, agent activity `fleet_states` and SSE `fleet.updated` use the same `FleetAgentView`. For each `(repo, agent)`, `outstanding_escalation_count` counts distinct outstanding work items. The optional `escalation` selects the newest outstanding item, or the newest unknown or resolved item if none are outstanding. Equal trigger times prefer the lexically greatest `event_id`. No trigger means no summary and a zero count.

The summary reports `occurred_at`, `state`, known `resolved_at`, and the original issue, trace, PR, stage, `reason_code`, label, `assigned_to`, `diagnostic_comment` and `checks` when available. References contain identifiers, not diagnostic text or URLs. PR-only triggers stay PR-only. Current work, liveness, `last_error` and historical escalation metrics are independent.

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

## Analytical Query Strategy and Performance Revisit Trigger

Change the aliases and validation rules for stored `copilot.completed` usage in [copilot_usage::decode](./src/copilot_usage.rs).
Agent analytics, KPI summaries, issue stage breakdowns and lifecycle reconciliation share this decoder.
Only an absent `ai_credits` key permits legacy `credits`. Credits must be finite and non-negative.
Input and output tokens are independent unsigned integers. Each measurement preserves explicit zero separately from missing or invalid data.
Services own event selection and presentation. KPI spend falls back to merged lifecycle totals only when the window contains no matching completions.

Analytical query services in `fabrica-telemetry` compute aggregations in memory over time-bounded, event-name-filtered, and work-item-scoped reads (`TelemetryStore::list_events_by_names`, `TelemetryStore::list_events_for_work_items`, `TelemetryStore::get_issue_lifecycle`, `TelemetryStore::get_issue_lifecycles_batch`, `TelemetryStore::list_known_repos`, and related primitives) rather than pushing dialect-specific aggregation SQL down into both `fabrica-telemetry-sqlite` and `fabrica-telemetry-postgres`. This keeps `TelemetryStore` compact, avoids duplicating aggregation SQL across SQLite and PostgreSQL, and keeps domain math directly testable against in-memory contract doubles.

Agent analytics and KPI summaries use [shared lifecycle queries](./src/lifecycle_queries.rs).
The store selects merged rows by repository, optional author and inclusive effective recency (`merged_at`, then `closed_at`, then `updated_at`).
Selected traces retain their full history for merge attribution and phase reconstruction. Reconciled follow-ups use the completion window, with a batched ownership lookup for missing parents on agent slices.

Live work selects only `in_progress`, `awaiting_review`, `awaiting_human_merge` and `escalated`, without a time cutoff.
`active_work` and `active_conwip` respect the author filter. Repository capacity ignores it and reuses the same live rows when no author is selected.
Analytics and reconciliation follow bounded pages to exhaustion. A store error or an empty or repeated continuation cursor fails the query instead of returning partial totals.

**Performance revisit trigger:** Migrate hot analytical aggregations from in-memory filtered reads to SQL pushdown if p95 analytical query latency becomes a bottleneck on large PostgreSQL deployments.
