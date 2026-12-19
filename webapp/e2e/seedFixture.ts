import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";
import { fileURLToPath } from "node:url";
import {
  AGENT_ALEJANDRO,
  AGENT_BEATRIZ,
  AGENT_CARLOS,
  CI_CHECK_NAME,
  COMMAND_FINGERPRINT,
  CONWIP_CAP_ALPHA,
  CONWIP_CAP_BETA,
  ISSUE_ALPHA_ACTIVE,
  ISSUE_ALPHA_ESCALATED,
  ISSUE_ALPHA_MERGED,
  ISSUE_BETA_HANDOFF,
  ISSUE_BETA_MERGED,
  PR_ALPHA_ACTIVE,
  PR_ALPHA_ESCALATED,
  PR_ALPHA_MERGED,
  PR_BETA_HANDOFF,
  PR_BETA_MERGED,
  REPO_ALPHA,
  REPO_BETA,
} from "./fixtureData.ts";

const E2E_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(E2E_DIR, "../..");

export interface SeedFixtureOptions {
  readonly apiBinaryPath?: string;
  readonly anchorMs?: number;
}

export function resolveApiBinaryPath(overridePath?: string): string {
  const envPath = overridePath ?? process.env["FABRICA_TELEMETRY_API_BIN"];
  if (envPath !== undefined && envPath.trim().length > 0) {
    const resolved = path.resolve(envPath.trim());
    if (!fs.existsSync(resolved)) {
      throw new Error(
        `FABRICA_TELEMETRY_API_BIN points to a missing binary: ${resolved}`,
      );
    }
    return resolved;
  }

  const exeSuffix = process.platform === "win32" ? ".exe" : "";
  const candidates = [
    path.join(
      REPO_ROOT,
      "target",
      "debug",
      `fabrica-telemetry-api${exeSuffix}`,
    ),
    path.join(
      REPO_ROOT,
      "target",
      "release",
      `fabrica-telemetry-api${exeSuffix}`,
    ),
  ].filter((candidate) => fs.existsSync(candidate));

  if (candidates.length === 0) {
    throw new Error(
      [
        "Unable to locate compiled fabrica-telemetry-api binary.",
        "Build the embedded webapp and API binary first from the repository root:",
        "  (cd webapp && npm run build) && cargo build -p fabrica-telemetry-api",
        "Or set FABRICA_TELEMETRY_API_BIN to an explicit binary path.",
      ].join("\n"),
    );
  }

  candidates.sort((left, right) => {
    const leftMtime = fs.statSync(left).mtimeMs;
    const rightMtime = fs.statSync(right).mtimeMs;
    return rightMtime - leftMtime;
  });

  const newest = candidates[0];
  if (newest === undefined) {
    throw new Error("No fabrica-telemetry-api binary candidate available");
  }
  return newest;
}

function isoAt(anchorMs: number, offsetMs: number): string {
  return new Date(anchorMs + offsetMs).toISOString();
}

function minutes(count: number): number {
  return count * 60_000;
}

function seconds(count: number): number {
  return count * 1_000;
}

function makeTraceId(repo: string, issueNumber: number): string {
  return `trace-${repo.replace("/", "-")}-${issueNumber}`;
}

/**
 * Runs canonical `fabrica-telemetry-api --migrate-only` migrations on `dbPath`
 * and populates a deterministic multi-repo SQLite fixture covering all active
 * Observability Web UI views and routes, `[bot]` agent identities, ADR 0018
 * Factory Metrics (Band 1 CONWIP caps & escalated work, Band 2 autonomous +
 * human-merged throughput and 8-bucket Option A rework sub-attribution, Band 3
 * PR+main and PR-only CI baselines), and the Issue Trace Gantt timeline.
 */
export function seedFixtureDatabase(
  dbPath: string,
  options: SeedFixtureOptions = {},
): void {
  const apiBinary = resolveApiBinaryPath(options.apiBinaryPath);
  const resolvedDbPath = path.resolve(dbPath);
  fs.mkdirSync(path.dirname(resolvedDbPath), { recursive: true });

  // Remove any stale SQLite files at the target path so seeding is idempotent.
  for (const suffix of ["", "-wal", "-shm"]) {
    const target = `${resolvedDbPath}${suffix}`;
    if (fs.existsSync(target)) {
      fs.unlinkSync(target);
    }
  }

  execFileSync(
    apiBinary,
    ["--migrate-only", "--database-url", resolvedDbPath],
    {
      stdio: ["ignore", "pipe", "pipe"],
      env: {
        PATH: process.env["PATH"] ?? "",
        HOME: process.env["HOME"] ?? "",
        TMPDIR: process.env["TMPDIR"] ?? "",
      },
    },
  );

  // Round down to the nearest second for clean deterministic RFC 3339 timestamps
  // anchored within the active rolling 24h / 7d windows.
  const rawAnchor = options.anchorMs ?? Date.now();
  const anchorMs = Math.floor(rawAnchor / 1_000) * 1_000;

  const traceAlphaMerged = makeTraceId(REPO_ALPHA, ISSUE_ALPHA_MERGED);
  const traceAlphaActive = makeTraceId(REPO_ALPHA, ISSUE_ALPHA_ACTIVE);
  const traceAlphaEscalated = makeTraceId(REPO_ALPHA, ISSUE_ALPHA_ESCALATED);
  const traceBetaMerged = makeTraceId(REPO_BETA, ISSUE_BETA_MERGED);
  const traceBetaHandoff = makeTraceId(REPO_BETA, ISSUE_BETA_HANDOFF);

  const hostProfileLinuxArm = JSON.stringify({
    os: "linux",
    arch: "aarch64",
    cpu_count: 8,
    containerized: true,
  });
  const hostProfileLinuxX64 = JSON.stringify({
    os: "linux",
    arch: "x86_64",
    cpu_count: 16,
    containerized: true,
  });

  const db = new DatabaseSync(resolvedDbPath);
  try {
    db.exec("BEGIN IMMEDIATE");

    const insertEvent = db.prepare(`
      INSERT INTO telemetry_events (
        event_id, telemetry_schema_version, ts, level, event, agent, repo,
        run_id, workflow, stage, issue_number, issue_trace_id, pr_number,
        base_sha, head_sha, merge_commit_sha, copilot_session_id, fields_json
      ) VALUES (
        ?, 1, ?, ?, ?, ?, ?,
        ?, 'feature_delivery', ?, ?, ?, ?,
        ?, ?, ?, ?, ?
      )
    `);

    const insertFleet = db.prepare(`
      INSERT INTO agent_fleet_state (
        repo, agent, run_id, runner_version, host_profile_json, reported_state,
        workflow, stage, stage_started_at, issue_number, issue_trace_id, pr_number,
        model, active_issue_count, polling_interval_seconds,
        heartbeat_interval_seconds, max_active_backlog_items, last_error,
        last_seen_at, stopped_at
      ) VALUES (
        ?, ?, ?, ?, ?, ?,
        'feature_delivery', ?, ?, ?, ?, ?,
        ?, ?, ?,
        ?, ?, ?,
        ?, ?
      )
    `);

    const insertGitHubEvent = db.prepare(`
      INSERT INTO github_timeline_events (
        repo, entity_type, entity_number, github_event_id, event_type, actor,
        label_name, pr_number, merge_commit_sha, state_reason, occurred_at
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
    `);

    const insertLifecycle = db.prepare(`
      INSERT INTO issue_lifecycles (
        repo, issue_number, issue_trace_id, status, owner_agent, pr_number,
        issue_created_at, triage_completed_at, first_claimed_at, pr_opened_at,
        handoff_at, merged_at, closed_at, merged_by,
        lead_time_ms, cycle_time_ms,
        pre_claim_triage_wait_ms, pre_claim_backlog_wait_ms,
        active_agent_execution_ms, remote_ci_wait_ms,
        peer_review_queue_wait_ms, human_wait_ms, unattributed_gap_ms,
        rework_ms, rework_active_agent_execution_ms,
        rework_remote_ci_wait_ms, rework_peer_review_queue_wait_ms,
        rework_rounds, review_rounds, escalation_count,
        total_ai_credits, total_input_tokens, total_output_tokens, updated_at
      ) VALUES (
        ?, ?, ?, ?, ?, ?,
        ?, ?, ?, ?,
        ?, ?, ?, ?,
        ?, ?,
        ?, ?,
        ?, ?,
        ?, ?, ?,
        ?, ?,
        ?, ?,
        ?, ?, ?,
        ?, ?, ?, ?
      )
    `);

    const insertParticipant = db.prepare(`
      INSERT INTO issue_participants (
        repo, issue_number, issue_trace_id, agent, role, first_seen_at, last_seen_at
      ) VALUES (?, ?, ?, ?, ?, ?, ?)
    `);

    const insertBaseline = db.prepare(`
      INSERT INTO execution_baselines (
        event_id, repo, agent, source, category, command_fingerprint, check_name,
        cache_state, host_profile_hash, runner_label, branch_context,
        base_sha, head_sha, merge_commit_sha, duration_ms, exit_code, conclusion, ts
      ) VALUES (
        ?, ?, ?, ?, ?, ?, ?,
        ?, ?, ?, ?,
        ?, ?, ?, ?, ?, ?, ?
      )
    `);

    // -----------------------------------------------------------------------
    // 1. Live Fleet State across both repos (`active`, `idle`, `stale`)
    // -----------------------------------------------------------------------
    insertFleet.run(
      REPO_ALPHA,
      AGENT_ALEJANDRO,
      "run-alpha-alejandro-1",
      "0.4.0",
      hostProfileLinuxArm,
      "active",
      "implementation",
      isoAt(anchorMs, -minutes(12)),
      ISSUE_ALPHA_ACTIVE,
      traceAlphaActive,
      PR_ALPHA_ACTIVE,
      "claude-sonnet-4",
      1,
      30,
      30,
      CONWIP_CAP_ALPHA,
      null,
      isoAt(anchorMs, -seconds(10)),
      null,
    );

    insertFleet.run(
      REPO_BETA,
      AGENT_ALEJANDRO,
      "run-beta-alejandro-1",
      "0.4.0",
      hostProfileLinuxArm,
      "idle",
      null,
      null,
      null,
      null,
      null,
      "claude-sonnet-4",
      0,
      30,
      30,
      CONWIP_CAP_BETA,
      null,
      isoAt(anchorMs, -seconds(15)),
      null,
    );

    insertFleet.run(
      REPO_BETA,
      AGENT_BEATRIZ,
      "run-beta-beatriz-1",
      "0.4.0",
      hostProfileLinuxX64,
      "active",
      "review",
      isoAt(anchorMs, -minutes(7)),
      ISSUE_BETA_HANDOFF,
      traceBetaHandoff,
      PR_BETA_HANDOFF,
      "gpt-5.3-codex",
      1,
      30,
      30,
      CONWIP_CAP_BETA,
      null,
      isoAt(anchorMs, -seconds(12)),
      null,
    );

    insertFleet.run(
      REPO_ALPHA,
      AGENT_CARLOS,
      "run-alpha-carlos-1",
      "0.4.0",
      hostProfileLinuxX64,
      "active",
      "implementation",
      isoAt(anchorMs, -minutes(25)),
      null,
      null,
      null,
      "claude-sonnet-4",
      0,
      30,
      30,
      CONWIP_CAP_ALPHA,
      "transient git fetch timeout",
      isoAt(anchorMs, -seconds(180)),
      null,
    );

    // -----------------------------------------------------------------------
    // 2. Issue Lifecycles (2 merged [1 human + 1 autonomous] + 2 CONWIP + 1 escalated)
    // -----------------------------------------------------------------------
    // octo/alpha#101 (Human-merged): 7 raw / 8 Option A additive buckets sum to exact 7_200_000ms (120m),
    // with rework_ms=180_000 cleanly attributed to exec(90_000) + CI(60_000) + review(30_000).
    insertLifecycle.run(
      REPO_ALPHA,
      ISSUE_ALPHA_MERGED,
      traceAlphaMerged,
      "merged",
      AGENT_ALEJANDRO,
      PR_ALPHA_MERGED,
      isoAt(anchorMs, -minutes(180)),
      isoAt(anchorMs, -minutes(165)),
      isoAt(anchorMs, -minutes(145)),
      isoAt(anchorMs, -minutes(128)),
      isoAt(anchorMs, -minutes(90)),
      isoAt(anchorMs, -minutes(60)),
      isoAt(anchorMs, -minutes(60)),
      "octo-maintainer",
      7_200_000,
      5_100_000,
      900_000,
      1_200_000,
      1_260_000,
      600_000,
      480_000,
      1_800_000,
      960_000,
      180_000,
      90_000,
      60_000,
      30_000,
      1,
      1,
      0,
      2.2,
      27_500,
      6_300,
      isoAt(anchorMs, -minutes(60)),
    );

    // octo/alpha#102 (In Progress): active CONWIP (In Flight) on octo/alpha
    insertLifecycle.run(
      REPO_ALPHA,
      ISSUE_ALPHA_ACTIVE,
      traceAlphaActive,
      "in_progress",
      AGENT_ALEJANDRO,
      PR_ALPHA_ACTIVE,
      isoAt(anchorMs, -minutes(45)),
      isoAt(anchorMs, -minutes(35)),
      isoAt(anchorMs, -minutes(25)),
      isoAt(anchorMs, -minutes(12)),
      null,
      null,
      null,
      null,
      null,
      null,
      600_000,
      600_000,
      780_000,
      0,
      0,
      0,
      0,
      0,
      0,
      0,
      0,
      0,
      0,
      0,
      0.9,
      12_000,
      2_800,
      isoAt(anchorMs, -minutes(5)),
    );

    // octo/alpha#103 (Escalated): excluded from active CONWIP slots (rendered adjacent to gauge)
    insertLifecycle.run(
      REPO_ALPHA,
      ISSUE_ALPHA_ESCALATED,
      traceAlphaEscalated,
      "escalated",
      AGENT_CARLOS,
      PR_ALPHA_ESCALATED,
      isoAt(anchorMs, -minutes(75)),
      isoAt(anchorMs, -minutes(68)),
      isoAt(anchorMs, -minutes(60)),
      isoAt(anchorMs, -minutes(42)),
      null,
      null,
      null,
      null,
      null,
      null,
      420_000,
      480_000,
      900_000,
      300_000,
      0,
      0,
      0,
      0,
      0,
      0,
      0,
      0,
      0,
      1,
      0.8,
      10_400,
      2_300,
      isoAt(anchorMs, -minutes(18)),
    );

    // octo/beta#301 (Autonomous merge): 7 raw / 8 Option A additive buckets sum to exact 5_400_000ms (90m),
    // with human_wait_ms=0 and rework_ms=120_000 cleanly attributed to exec(60_000) + CI(30_000) + review(30_000).
    insertLifecycle.run(
      REPO_BETA,
      ISSUE_BETA_MERGED,
      traceBetaMerged,
      "merged",
      AGENT_BEATRIZ,
      PR_BETA_MERGED,
      isoAt(anchorMs, -minutes(150)),
      isoAt(anchorMs, -minutes(140)),
      isoAt(anchorMs, -minutes(125)),
      isoAt(anchorMs, -minutes(105)),
      null,
      isoAt(anchorMs, -minutes(60)),
      isoAt(anchorMs, -minutes(60)),
      AGENT_BEATRIZ,
      5_400_000,
      3_900_000,
      600_000,
      900_000,
      1_500_000,
      900_000,
      840_000,
      0,
      660_000,
      120_000,
      60_000,
      30_000,
      30_000,
      1,
      2,
      1,
      1.9,
      22_400,
      5_100,
      isoAt(anchorMs, -minutes(60)),
    );

    // octo/beta#302 (Awaiting Human Merge): active CONWIP & handoff on octo/beta
    insertLifecycle.run(
      REPO_BETA,
      ISSUE_BETA_HANDOFF,
      traceBetaHandoff,
      "awaiting_human_merge",
      AGENT_BEATRIZ,
      PR_BETA_HANDOFF,
      isoAt(anchorMs, -minutes(55)),
      isoAt(anchorMs, -minutes(48)),
      isoAt(anchorMs, -minutes(40)),
      isoAt(anchorMs, -minutes(22)),
      isoAt(anchorMs, -minutes(10)),
      null,
      null,
      null,
      null,
      null,
      420_000,
      480_000,
      660_000,
      300_000,
      240_000,
      600_000,
      0,
      0,
      0,
      0,
      0,
      0,
      1,
      0,
      1.1,
      14_200,
      3_100,
      isoAt(anchorMs, -minutes(4)),
    );

    // -----------------------------------------------------------------------
    // 3. Issue Participants (cross-repo authoring + peer review)
    // -----------------------------------------------------------------------
    insertParticipant.run(
      REPO_ALPHA,
      ISSUE_ALPHA_MERGED,
      traceAlphaMerged,
      AGENT_ALEJANDRO,
      "author",
      isoAt(anchorMs, -minutes(145)),
      isoAt(anchorMs, -minutes(60)),
    );
    insertParticipant.run(
      REPO_ALPHA,
      ISSUE_ALPHA_MERGED,
      traceAlphaMerged,
      AGENT_BEATRIZ,
      "reviewer",
      isoAt(anchorMs, -minutes(110)),
      isoAt(anchorMs, -minutes(103)),
    );
    insertParticipant.run(
      REPO_ALPHA,
      ISSUE_ALPHA_ACTIVE,
      traceAlphaActive,
      AGENT_ALEJANDRO,
      "author",
      isoAt(anchorMs, -minutes(25)),
      isoAt(anchorMs, -minutes(5)),
    );
    insertParticipant.run(
      REPO_ALPHA,
      ISSUE_ALPHA_ESCALATED,
      traceAlphaEscalated,
      AGENT_CARLOS,
      "author",
      isoAt(anchorMs, -minutes(60)),
      isoAt(anchorMs, -minutes(18)),
    );
    insertParticipant.run(
      REPO_BETA,
      ISSUE_BETA_MERGED,
      traceBetaMerged,
      AGENT_BEATRIZ,
      "author",
      isoAt(anchorMs, -minutes(125)),
      isoAt(anchorMs, -minutes(60)),
    );
    insertParticipant.run(
      REPO_BETA,
      ISSUE_BETA_MERGED,
      traceBetaMerged,
      AGENT_ALEJANDRO,
      "reviewer",
      isoAt(anchorMs, -minutes(98)),
      isoAt(anchorMs, -minutes(90)),
    );
    insertParticipant.run(
      REPO_BETA,
      ISSUE_BETA_HANDOFF,
      traceBetaHandoff,
      AGENT_BEATRIZ,
      "author",
      isoAt(anchorMs, -minutes(40)),
      isoAt(anchorMs, -minutes(4)),
    );

    // -----------------------------------------------------------------------
    // 4. GitHub Timeline Events (triage removal, human pause label, merge)
    // -----------------------------------------------------------------------
    insertGitHubEvent.run(
      REPO_ALPHA,
      "issue",
      ISSUE_ALPHA_MERGED,
      "gh-alpha-101-unlabeled-triage",
      "unlabeled",
      "octo-maintainer",
      "needs-triage",
      null,
      null,
      null,
      isoAt(anchorMs, -minutes(165)),
    );
    insertGitHubEvent.run(
      REPO_ALPHA,
      "pr",
      PR_ALPHA_MERGED,
      "gh-alpha-101-merged",
      "merged",
      "octo-maintainer",
      null,
      PR_ALPHA_MERGED,
      "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2",
      null,
      isoAt(anchorMs, -minutes(60)),
    );
    insertGitHubEvent.run(
      REPO_BETA,
      "issue",
      ISSUE_BETA_MERGED,
      "gh-beta-301-unlabeled-triage",
      "unlabeled",
      "octo-maintainer",
      "needs-triage",
      null,
      null,
      null,
      isoAt(anchorMs, -minutes(140)),
    );
    insertGitHubEvent.run(
      REPO_BETA,
      "pr",
      PR_BETA_MERGED,
      "gh-beta-301-merged",
      "merged",
      AGENT_BEATRIZ,
      null,
      PR_BETA_MERGED,
      "b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3",
      null,
      isoAt(anchorMs, -minutes(60)),
    );

    // -----------------------------------------------------------------------
    // 5. Runner Telemetry Events (timeline spans, handoffs, reviews, locks, anomalies)
    // -----------------------------------------------------------------------
    // octo/alpha#101 full multi-agent trace (powers Gantt timeline, human pause, handoff)
    insertEvent.run(
      "evt-alpha-101-claim",
      isoAt(anchorMs, -minutes(145)),
      "info",
      "work.claimed",
      AGENT_ALEJANDRO,
      REPO_ALPHA,
      "run-alpha-alejandro-0",
      "work_selection",
      ISSUE_ALPHA_MERGED,
      traceAlphaMerged,
      null,
      null,
      null,
      null,
      null,
      JSON.stringify({ work_type: "issue" }),
    );
    insertEvent.run(
      "evt-alpha-101-impl-copilot",
      isoAt(anchorMs, -minutes(130)),
      "info",
      "copilot.completed",
      AGENT_ALEJANDRO,
      REPO_ALPHA,
      "run-alpha-alejandro-0",
      "implementation",
      ISSUE_ALPHA_MERGED,
      traceAlphaMerged,
      PR_ALPHA_MERGED,
      "0000000000000000000000000000000000000101",
      "1111111111111111111111111111111111111101",
      null,
      "sess-alpha-101-impl",
      JSON.stringify({
        model: "claude-sonnet-4",
        duration_ms: 900_000,
        input_tokens: 18_000,
        output_tokens: 4_200,
        ai_credits: 1.4,
      }),
    );
    insertEvent.run(
      "evt-alpha-101-pr-opened",
      isoAt(anchorMs, -minutes(128)),
      "info",
      "pr.opened",
      AGENT_ALEJANDRO,
      REPO_ALPHA,
      "run-alpha-alejandro-0",
      "implementation",
      ISSUE_ALPHA_MERGED,
      traceAlphaMerged,
      PR_ALPHA_MERGED,
      "0000000000000000000000000000000000000101",
      "1111111111111111111111111111111111111101",
      null,
      null,
      JSON.stringify({ model: "claude-sonnet-4" }),
    );
    insertEvent.run(
      "evt-alpha-101-ci-run",
      isoAt(anchorMs, -minutes(118)),
      "info",
      "ci.run.completed",
      AGENT_ALEJANDRO,
      REPO_ALPHA,
      "run-alpha-alejandro-0",
      "ci_fix",
      ISSUE_ALPHA_MERGED,
      traceAlphaMerged,
      PR_ALPHA_MERGED,
      "0000000000000000000000000000000000000101",
      "1111111111111111111111111111111111111101",
      null,
      null,
      JSON.stringify({ wait_ms: 600_000, conclusion: "success" }),
    );
    insertEvent.run(
      "evt-alpha-101-review-claim",
      isoAt(anchorMs, -minutes(110)),
      "info",
      "work.claimed",
      AGENT_BEATRIZ,
      REPO_ALPHA,
      "run-alpha-beatriz-0",
      "review",
      ISSUE_ALPHA_MERGED,
      traceAlphaMerged,
      PR_ALPHA_MERGED,
      null,
      "1111111111111111111111111111111111111101",
      null,
      null,
      JSON.stringify({ work_type: "pr_review", queue_wait_ms: 480_000 }),
    );
    insertEvent.run(
      "evt-alpha-101-review-copilot",
      isoAt(anchorMs, -minutes(104)),
      "info",
      "copilot.completed",
      AGENT_BEATRIZ,
      REPO_ALPHA,
      "run-alpha-beatriz-0",
      "review",
      ISSUE_ALPHA_MERGED,
      traceAlphaMerged,
      PR_ALPHA_MERGED,
      null,
      "1111111111111111111111111111111111111101",
      null,
      "sess-alpha-101-review",
      JSON.stringify({
        model: "gpt-5.3-codex",
        duration_ms: 360_000,
        input_tokens: 9_500,
        output_tokens: 2_100,
        ai_credits: 0.8,
      }),
    );
    insertEvent.run(
      "evt-alpha-101-review-submitted",
      isoAt(anchorMs, -minutes(103)),
      "info",
      "review.submitted",
      AGENT_BEATRIZ,
      REPO_ALPHA,
      "run-alpha-beatriz-0",
      "review",
      ISSUE_ALPHA_MERGED,
      traceAlphaMerged,
      PR_ALPHA_MERGED,
      null,
      "1111111111111111111111111111111111111101",
      null,
      null,
      JSON.stringify({
        verdict: "approve",
        model: "gpt-5.3-codex",
        reviewer_model: "gpt-5.3-codex",
      }),
    );
    insertEvent.run(
      "evt-alpha-101-handoff",
      isoAt(anchorMs, -minutes(90)),
      "info",
      "pr.handoff_human_merge",
      AGENT_ALEJANDRO,
      REPO_ALPHA,
      "run-alpha-alejandro-0",
      "merge_handoff",
      ISSUE_ALPHA_MERGED,
      traceAlphaMerged,
      PR_ALPHA_MERGED,
      null,
      "1111111111111111111111111111111111111101",
      null,
      null,
      JSON.stringify({ reason: "require_human_paths" }),
    );
    insertEvent.run(
      "evt-alpha-101-merged",
      isoAt(anchorMs, -minutes(60)),
      "info",
      "pr.merged_reconciled",
      AGENT_ALEJANDRO,
      REPO_ALPHA,
      "run-alpha-alejandro-0",
      "merge_handoff",
      ISSUE_ALPHA_MERGED,
      traceAlphaMerged,
      PR_ALPHA_MERGED,
      null,
      "1111111111111111111111111111111111111101",
      "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2",
      null,
      JSON.stringify({ merged_by: "octo-maintainer" }),
    );

    // octo/beta#301 runner events (for review effectiveness, KPIs, and beta scoping)
    insertEvent.run(
      "evt-beta-301-claim",
      isoAt(anchorMs, -minutes(125)),
      "info",
      "work.claimed",
      AGENT_BEATRIZ,
      REPO_BETA,
      "run-beta-beatriz-0",
      "work_selection",
      ISSUE_BETA_MERGED,
      traceBetaMerged,
      null,
      null,
      null,
      null,
      null,
      JSON.stringify({ work_type: "issue" }),
    );
    insertEvent.run(
      "evt-beta-301-impl-copilot",
      isoAt(anchorMs, -minutes(107)),
      "info",
      "copilot.completed",
      AGENT_BEATRIZ,
      REPO_BETA,
      "run-beta-beatriz-0",
      "implementation",
      ISSUE_BETA_MERGED,
      traceBetaMerged,
      PR_BETA_MERGED,
      "0000000000000000000000000000000000000301",
      "2222222222222222222222222222222222222301",
      null,
      "sess-beta-301-impl",
      JSON.stringify({
        model: "gpt-5.3-codex",
        duration_ms: 720_000,
        input_tokens: 15_000,
        output_tokens: 3_500,
        ai_credits: 1.2,
      }),
    );
    insertEvent.run(
      "evt-beta-301-pr-opened",
      isoAt(anchorMs, -minutes(105)),
      "info",
      "pr.opened",
      AGENT_BEATRIZ,
      REPO_BETA,
      "run-beta-beatriz-0",
      "implementation",
      ISSUE_BETA_MERGED,
      traceBetaMerged,
      PR_BETA_MERGED,
      "0000000000000000000000000000000000000301",
      "2222222222222222222222222222222222222301",
      null,
      null,
      JSON.stringify({ model: "gpt-5.3-codex" }),
    );
    insertEvent.run(
      "evt-beta-301-review-claim",
      isoAt(anchorMs, -minutes(98)),
      "info",
      "work.claimed",
      AGENT_ALEJANDRO,
      REPO_BETA,
      "run-beta-alejandro-0",
      "review",
      ISSUE_BETA_MERGED,
      traceBetaMerged,
      PR_BETA_MERGED,
      null,
      "2222222222222222222222222222222222222301",
      null,
      null,
      JSON.stringify({ work_type: "pr_review", queue_wait_ms: 420_000 }),
    );
    insertEvent.run(
      "evt-beta-301-review-copilot",
      isoAt(anchorMs, -minutes(92)),
      "info",
      "copilot.completed",
      AGENT_ALEJANDRO,
      REPO_BETA,
      "run-beta-alejandro-0",
      "review",
      ISSUE_BETA_MERGED,
      traceBetaMerged,
      PR_BETA_MERGED,
      null,
      "2222222222222222222222222222222222222301",
      null,
      "sess-beta-301-review",
      JSON.stringify({
        model: "claude-sonnet-4",
        duration_ms: 360_000,
        input_tokens: 7_400,
        output_tokens: 1_600,
        ai_credits: 0.7,
      }),
    );
    insertEvent.run(
      "evt-beta-301-review-submitted",
      isoAt(anchorMs, -minutes(90)),
      "info",
      "review.submitted",
      AGENT_ALEJANDRO,
      REPO_BETA,
      "run-beta-alejandro-0",
      "review",
      ISSUE_BETA_MERGED,
      traceBetaMerged,
      PR_BETA_MERGED,
      null,
      "2222222222222222222222222222222222222301",
      null,
      null,
      JSON.stringify({
        verdict: "approve",
        model: "claude-sonnet-4",
        reviewer_model: "claude-sonnet-4",
      }),
    );
    insertEvent.run(
      "evt-beta-301-escalation",
      isoAt(anchorMs, -minutes(85)),
      "warn",
      "escalation.triggered",
      AGENT_BEATRIZ,
      REPO_BETA,
      "run-beta-beatriz-0",
      "ci_fix",
      ISSUE_BETA_MERGED,
      traceBetaMerged,
      PR_BETA_MERGED,
      null,
      null,
      null,
      null,
      JSON.stringify({ reason: "ci_failure" }),
    );
    const escalation = {
      event_id: "evt-alpha-103-escalation",
      occurred_at: isoAt(anchorMs, -minutes(18)),
      stage: "ci_fix",
      issue_number: ISSUE_ALPHA_ESCALATED,
      issue_trace_id: traceAlphaEscalated,
      pr_number: PR_ALPHA_ESCALATED,
    };
    const diagnostic = {
      reason_code: "max_ci_fix_attempts_exceeded",
      assigned_to: "octo-maintainer",
      label: "needs-human",
      diagnostic_comment: {
        target_kind: "pr",
        target_number: PR_ALPHA_ESCALATED,
        comment_id: 9876,
      },
      checks: [
        { check_kind: "check_run", check_id: 123, workflow_run_id: 456 },
      ],
    };
    insertEvent.run(
      escalation.event_id,
      escalation.occurred_at,
      "warn",
      "escalation.triggered",
      AGENT_CARLOS,
      REPO_ALPHA,
      "run-alpha-carlos-1",
      escalation.stage,
      escalation.issue_number,
      escalation.issue_trace_id,
      escalation.pr_number,
      null,
      null,
      null,
      null,
      JSON.stringify(diagnostic),
    );
    insertGitHubEvent.run(
      REPO_ALPHA,
      "issue",
      ISSUE_ALPHA_ESCALATED,
      "gh-alpha-103-labeled",
      "labeled",
      AGENT_CARLOS,
      diagnostic.label,
      null,
      null,
      null,
      escalation.occurred_at,
    );
    // Direct fixture inserts bypass the ingestion-time Fleet projection.
    db.prepare(
      `
      INSERT INTO fleet_escalations (
        repo, work_key, issue_number, pr_number, agent, occurred_at, event_id, outstanding, summary
      ) VALUES (?, ?, ?, ?, ?, ?, ?, 1, ?)
    `,
    ).run(
      REPO_ALPHA,
      ISSUE_ALPHA_ESCALATED,
      ISSUE_ALPHA_ESCALATED,
      PR_ALPHA_ESCALATED,
      AGENT_CARLOS,
      escalation.occurred_at,
      escalation.event_id,
      JSON.stringify({ ...escalation, ...diagnostic, state: "outstanding" }),
    );
    insertEvent.run(
      "evt-beta-301-merged",
      isoAt(anchorMs, -minutes(60)),
      "info",
      "pr.merged",
      AGENT_BEATRIZ,
      REPO_BETA,
      "run-beta-beatriz-0",
      "merge_handoff",
      ISSUE_BETA_MERGED,
      traceBetaMerged,
      PR_BETA_MERGED,
      null,
      "2222222222222222222222222222222222222301",
      "b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3",
      null,
      JSON.stringify({ merged_by: AGENT_BEATRIZ }),
    );

    // Direct SQL fixtures bypass the ingest-time delivery projections.
    db.exec(`
      INSERT INTO delivery_snapshots (repo, pr_number, merged_at, actor, sha)
      SELECT repo, pr_number, occurred_at, actor, merge_commit_sha
      FROM github_timeline_events WHERE entity_type = 'pr' AND event_type = 'merged';
      INSERT INTO merge_ci (repo, pr_number) SELECT repo, pr_number FROM delivery_snapshots;
      INSERT INTO delivery_execution (seq, repo, agent, start_ms, end_ms, reviewer)
      SELECT seq, repo, agent, unixepoch(ts) * 1000 - json_extract(fields_json, '$.duration_ms'),
             unixepoch(ts) * 1000, stage = 'review'
      FROM telemetry_events WHERE event = 'copilot.completed';
    `);

    // Lock health and backlog diagnostics events across both repos
    insertEvent.run(
      "evt-alpha-lock-acquired",
      isoAt(anchorMs, -minutes(40)),
      "info",
      "lock.acquired",
      AGENT_ALEJANDRO,
      REPO_ALPHA,
      "run-alpha-alejandro-1",
      "work_selection",
      ISSUE_ALPHA_ACTIVE,
      traceAlphaActive,
      null,
      null,
      null,
      null,
      null,
      JSON.stringify({ wait_ms: 420 }),
    );
    insertEvent.run(
      "evt-alpha-lock-contention",
      isoAt(anchorMs, -minutes(39)),
      "warn",
      "lock.contention",
      AGENT_CARLOS,
      REPO_ALPHA,
      "run-alpha-carlos-1",
      "work_selection",
      null,
      null,
      null,
      null,
      null,
      null,
      null,
      JSON.stringify({ holder: AGENT_ALEJANDRO }),
    );
    insertEvent.run(
      "evt-alpha-lock-released",
      isoAt(anchorMs, -minutes(38)),
      "info",
      "lock.released",
      AGENT_ALEJANDRO,
      REPO_ALPHA,
      "run-alpha-alejandro-1",
      "work_selection",
      ISSUE_ALPHA_ACTIVE,
      traceAlphaActive,
      null,
      null,
      null,
      null,
      null,
      JSON.stringify({ hold_ms: 1_850 }),
    );
    insertEvent.run(
      "evt-alpha-backlog-malformed",
      isoAt(anchorMs, -minutes(30)),
      "warn",
      "backlog.row_malformed",
      AGENT_ALEJANDRO,
      REPO_ALPHA,
      "run-alpha-alejandro-1",
      "work_selection",
      null,
      null,
      null,
      null,
      null,
      null,
      null,
      JSON.stringify({ line: 14 }),
    );
    insertEvent.run(
      "evt-beta-lock-acquired",
      isoAt(anchorMs, -minutes(35)),
      "info",
      "lock.acquired",
      AGENT_BEATRIZ,
      REPO_BETA,
      "run-beta-beatriz-1",
      "work_selection",
      ISSUE_BETA_HANDOFF,
      traceBetaHandoff,
      null,
      null,
      null,
      null,
      null,
      JSON.stringify({ wait_ms: 280 }),
    );
    insertEvent.run(
      "evt-beta-lock-released",
      isoAt(anchorMs, -minutes(34)),
      "info",
      "lock.released",
      AGENT_BEATRIZ,
      REPO_BETA,
      "run-beta-beatriz-1",
      "work_selection",
      ISSUE_BETA_HANDOFF,
      traceBetaHandoff,
      null,
      null,
      null,
      null,
      null,
      JSON.stringify({ hold_ms: 1_120 }),
    );
    insertEvent.run(
      "evt-beta-backlog-prereq-anomaly",
      isoAt(anchorMs, -minutes(28)),
      "warn",
      "backlog.prerequisite_anomaly",
      AGENT_BEATRIZ,
      REPO_BETA,
      "run-beta-beatriz-1",
      "work_selection",
      null,
      null,
      null,
      null,
      null,
      null,
      null,
      JSON.stringify({ issue: 309 }),
    );

    // -----------------------------------------------------------------------
    // 6. Rolling Command & CI Execution Baselines (powers TrendSparkline charts)
    // -----------------------------------------------------------------------
    // octo/alpha seeds both PR and post-merge main CI baselines (comparison view);
    // octo/beta seeds PR-only CI baselines (exercises ADR 0018 simplified CI view).
    // Command baselines remain seeded to prove the UI no longer renders them.
    const repoConfigs = [
      {
        repo: REPO_ALPHA,
        agent: AGENT_ALEJANDRO,
        key: "alpha",
        seedPostMergeCi: true,
      },
      {
        repo: REPO_BETA,
        agent: AGENT_BEATRIZ,
        key: "beta",
        seedPostMergeCi: false,
      },
    ] as const;

    const commandDurationsPr = [42_000, 44_500, 41_200, 43_800];
    const commandDurationsMain = [38_000, 39_100, 37_500, 38_400];
    const ciDurationsPr = [115_000, 121_000, 118_500, 112_000];
    const ciDurationsMain = [104_000, 108_000, 102_500, 105_000];

    for (const cfg of repoConfigs) {
      commandDurationsPr.forEach((durationMs, idx) => {
        insertBaseline.run(
          `base-cmd-pr-${cfg.key}-${idx}`,
          cfg.repo,
          cfg.agent,
          "runner_gate",
          "check",
          COMMAND_FINGERPRINT,
          null,
          "warm",
          "linux-aarch64-8c",
          null,
          "pr",
          `00000000000000000000000000000000000000a${idx}`,
          `11111111111111111111111111111111111111a${idx}`,
          null,
          durationMs,
          0,
          "success",
          isoAt(anchorMs, -minutes(120 - idx * 20)),
        );
      });

      commandDurationsMain.forEach((durationMs, idx) => {
        insertBaseline.run(
          `base-cmd-main-${cfg.key}-${idx}`,
          cfg.repo,
          cfg.agent,
          "runner_gate",
          "check",
          COMMAND_FINGERPRINT,
          null,
          "warm",
          "linux-aarch64-8c",
          null,
          "main",
          `00000000000000000000000000000000000000b${idx}`,
          null,
          `22222222222222222222222222222222222222b${idx}`,
          durationMs,
          0,
          "success",
          isoAt(anchorMs, -minutes(110 - idx * 20)),
        );
      });

      ciDurationsPr.forEach((durationMs, idx) => {
        insertBaseline.run(
          `base-ci-pr-${cfg.key}-${idx}`,
          cfg.repo,
          cfg.agent,
          "ci_check",
          "ci",
          null,
          CI_CHECK_NAME,
          null,
          null,
          "ubuntu-latest",
          "pr",
          `00000000000000000000000000000000000000c${idx}`,
          `11111111111111111111111111111111111111c${idx}`,
          null,
          durationMs,
          null,
          "success",
          isoAt(anchorMs, -minutes(115 - idx * 20)),
        );
      });

      if (cfg.seedPostMergeCi) {
        ciDurationsMain.forEach((durationMs, idx) => {
          insertBaseline.run(
            `base-ci-main-${cfg.key}-${idx}`,
            cfg.repo,
            cfg.agent,
            "ci_check",
            "ci",
            null,
            CI_CHECK_NAME,
            null,
            null,
            "ubuntu-latest",
            "main",
            `00000000000000000000000000000000000000d${idx}`,
            null,
            `22222222222222222222222222222222222222d${idx}`,
            durationMs,
            null,
            "success",
            isoAt(anchorMs, -minutes(105 - idx * 20)),
          );
        });
      }
    }

    db.exec("COMMIT");
  } catch (err) {
    try {
      db.exec("ROLLBACK");
    } catch {
      // Ignore rollback errors if transaction was not active.
    }
    throw err;
  } finally {
    db.close();
  }
}

function runCli(): void {
  const args = process.argv.slice(2);
  let dbPath: string | undefined;
  let apiBinaryPath: string | undefined;

  for (let i = 0; i < args.length; i += 1) {
    const arg = args[i];
    if (arg === "--db") {
      dbPath = args[i + 1];
      i += 1;
    } else if (arg === "--api-bin") {
      apiBinaryPath = args[i + 1];
      i += 1;
    }
  }

  if (dbPath === undefined || dbPath.trim().length === 0) {
    throw new Error(
      "Usage: node e2e/seedFixture.ts --db <sqlite-path> [--api-bin <binary-path>]",
    );
  }

  seedFixtureDatabase(
    dbPath,
    apiBinaryPath !== undefined ? { apiBinaryPath } : {},
  );
  process.stdout.write(`Seeded deterministic fixture DB at ${dbPath}\n`);
}

if (
  process.argv[1] !== undefined &&
  path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)
) {
  runCli();
}
