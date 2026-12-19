import { expect, test } from "@playwright/test";
import {
  AGENT_ALEJANDRO,
  ISSUE_ALPHA_ACTIVE,
  ISSUE_ALPHA_MERGED,
  PR_ALPHA_ACTIVE,
  REPO_ALPHA,
  REPO_BETA,
} from "./fixtureData.ts";
import {
  assertStrictUiCspHeader,
  assertZeroInlineStyleAttributes,
  attachBrowserGuards,
} from "./harness.ts";
import {
  assertNoPageReload,
  buildHeartbeatLogRecord,
  buildTelemetryLogRecord,
  captureServerSseFrame,
  captureSseLastEventIds,
  createDeferred,
  formatSsePayload,
  getStreamStatusCluster,
  ingestEvents,
  makeSyntheticBotAgent,
  markNoPageReloadSentinel,
  uniqueToken,
} from "./sseHelpers.ts";

test.describe("Real-browser live SSE streaming", () => {
  test("streams live fleet.updated and telemetry.event updates into / without a full page reload", async ({
    page,
    request,
  }) => {
    const guards = await attachBrowserGuards(page);
    const agent = makeSyntheticBotAgent("sse-live");
    const runId = uniqueToken("run-live");
    const reloadSentinel = uniqueToken("sentinel");

    const response = await page.goto("/", { waitUntil: "domcontentloaded" });
    assertStrictUiCspHeader(response, "/ (live SSE)");

    await expect(
      page.getByRole("heading", { level: 1, name: "Live Agent Fleet" }),
    ).toBeVisible();
    const statusCluster = getStreamStatusCluster(page);
    await expect(statusCluster).toContainText("Live");

    await markNoPageReloadSentinel(page, reloadSentinel);

    const startedEventName = uniqueToken("stage.started");
    const firstTs = new Date(Date.now() - 2_000).toISOString();
    await ingestEvents(request, [
      buildHeartbeatLogRecord({
        repo: REPO_ALPHA,
        agent,
        runId,
        stage: "implementation",
        model: "claude-sonnet-4",
        issueNumber: ISSUE_ALPHA_ACTIVE,
        prNumber: PR_ALPHA_ACTIVE,
        ts: firstTs,
      }),
      buildTelemetryLogRecord({
        repo: REPO_ALPHA,
        agent,
        runId,
        event: startedEventName,
        stage: "implementation",
        issueNumber: ISSUE_ALPHA_ACTIVE,
        prNumber: PR_ALPHA_ACTIVE,
        ts: firstTs,
      }),
    ]);

    const agentCard = page.getByRole("article", {
      name: `${agent} on ${REPO_ALPHA}`,
    });
    await expect(agentCard).toBeVisible();
    await expect(agentCard).toContainText("Stage 3 · Implementation");
    await expect(agentCard).toContainText("claude-sonnet-4");
    await expect(
      agentCard.getByRole("link", { name: `#${ISSUE_ALPHA_ACTIVE}` }),
    ).toBeVisible();

    const liveTailList = page.getByRole("list", {
      name: "Live telemetry events",
    });
    await expect(liveTailList).toBeVisible();
    await expect(liveTailList).toContainText(startedEventName);
    await expect(liveTailList).toContainText("runner.heartbeat");

    // Emit a follow-up heartbeat advancing stage and model in place.
    const secondTs = new Date().toISOString();
    await ingestEvents(request, [
      buildHeartbeatLogRecord({
        repo: REPO_ALPHA,
        agent,
        runId,
        stage: "review",
        model: "gpt-5.3-codex",
        issueNumber: ISSUE_ALPHA_ACTIVE,
        prNumber: PR_ALPHA_ACTIVE,
        ts: secondTs,
      }),
    ]);

    await expect(agentCard).toHaveCount(1);
    await expect(agentCard).toContainText("Stage 4 · Review");
    await expect(agentCard).toContainText("gpt-5.3-codex");

    await assertNoPageReload(page, reloadSentinel);
    await assertZeroInlineStyleAttributes(page, "/ live SSE updates");
    await guards.assertClean("/ live SSE updates");
  });

  test("enforces ?repo= scoping on live SSE fleet and event tail updates", async ({
    page,
    request,
  }) => {
    const guards = await attachBrowserGuards(page);
    const alphaAgent = makeSyntheticBotAgent("sse-scope-alpha");
    const betaAgent = makeSyntheticBotAgent("sse-scope-beta");
    const runId = uniqueToken("run-scope");
    const reloadSentinel = uniqueToken("sentinel");

    const scopedPath = `/?repo=${encodeURIComponent(REPO_ALPHA)}`;
    const response = await page.goto(scopedPath, {
      waitUntil: "domcontentloaded",
    });
    assertStrictUiCspHeader(response, scopedPath);

    await expect(page.getByLabel("Repository", { exact: true })).toHaveValue(
      REPO_ALPHA,
    );
    await expect(getStreamStatusCluster(page)).toContainText("Live");
    await markNoPageReloadSentinel(page, reloadSentinel);

    const betaEventName = uniqueToken("checks.failed.beta");
    const alphaEventName = uniqueToken("checks.passed.alpha");

    await ingestEvents(request, [
      buildHeartbeatLogRecord({
        repo: REPO_BETA,
        agent: betaAgent,
        runId,
        stage: "implementation",
        model: "claude-sonnet-4",
      }),
      buildTelemetryLogRecord({
        repo: REPO_BETA,
        agent: betaAgent,
        runId,
        event: betaEventName,
        level: "warn",
        stage: "implementation",
      }),
      buildHeartbeatLogRecord({
        repo: REPO_ALPHA,
        agent: alphaAgent,
        runId,
        stage: "review",
        model: "gpt-5.3-codex",
      }),
      buildTelemetryLogRecord({
        repo: REPO_ALPHA,
        agent: alphaAgent,
        runId,
        event: alphaEventName,
        stage: "review",
      }),
    ]);

    await expect(
      page.getByRole("article", { name: `${alphaAgent} on ${REPO_ALPHA}` }),
    ).toBeVisible();
    await expect(
      page.getByRole("article", { name: `${betaAgent} on ${REPO_BETA}` }),
    ).toHaveCount(0);

    const liveTailList = page.getByRole("list", {
      name: "Live telemetry events",
    });
    await expect(liveTailList).toContainText(alphaEventName);
    await expect(liveTailList).not.toContainText(betaEventName);

    await assertNoPageReload(page, reloadSentinel);
    await assertZeroInlineStyleAttributes(page, "/?repo= live SSE scoping");
    await guards.assertClean("/?repo= live SSE scoping");
  });
});

test.describe("SSE Last-Event-ID reconnection and replay", () => {
  test("reconnects with Last-Event-ID after a transient drop, replays missed events, and restores Live status", async ({
    page,
    request,
    baseURL,
  }) => {
    const guards = await attachBrowserGuards(page);
    const agent = makeSyntheticBotAgent("sse-replay");
    const runId = uniqueToken("run-replay");
    const reloadSentinel = uniqueToken("sentinel");

    if (baseURL === undefined) {
      throw new Error("Expected Playwright baseURL to be configured");
    }

    // Ingest Event 1 against the live server and capture its canonical SSE frame & store seq.
    const event1Name = uniqueToken("stage.started.initial");
    const event1Id = uniqueToken("evt-initial");
    const helperStreamUrl = `${baseURL}/v1/stream/events?topics=events&repo=${encodeURIComponent(REPO_ALPHA)}&agent=${encodeURIComponent(agent)}`;

    const capturedInitialFrame = await captureServerSseFrame(
      helperStreamUrl,
      async () => {
        await ingestEvents(request, [
          buildTelemetryLogRecord({
            repo: REPO_ALPHA,
            agent,
            runId,
            event: event1Name,
            eventId: event1Id,
            stage: "implementation",
          }),
        ]);
      },
      (frame) =>
        frame.event === "telemetry.event" && frame.data.includes(event1Id),
    );

    const initialSeq = capturedInitialFrame.id;
    expect(
      initialSeq,
      "Expected canonical numeric SSE id on initial telemetry.event frame",
    ).not.toBeNull();
    if (initialSeq === null) {
      throw new Error("Missing SSE id on captured initial telemetry.event");
    }

    let sseRequestIndex = 0;
    const reconnectArrived = createDeferred();
    const releaseReconnect = createDeferred();
    const lastEventIdCapture = await captureSseLastEventIds(page);

    try {
      await page.route("**/v1/stream/events*", async (route) => {
        sseRequestIndex += 1;

        if (sseRequestIndex === 1) {
          // Deliver the authentic initial frame, then close (EOF) to simulate a transient drop.
          await route.fulfill({
            status: 200,
            headers: {
              "content-type": "text/event-stream; charset=utf-8",
              "cache-control": "no-cache",
            },
            body: formatSsePayload(
              [
                {
                  id: initialSeq,
                  event: "telemetry.event",
                  data: capturedInitialFrame.data,
                },
              ],
              { retryMs: 150 },
            ),
          });
          return;
        }

        if (sseRequestIndex === 2) {
          reconnectArrived.resolve();
          await releaseReconnect.promise;
          await route.continue();
          return;
        }

        await route.continue();
      });

      const scopedPath = `/?repo=${encodeURIComponent(REPO_ALPHA)}&agent=${encodeURIComponent(agent)}`;
      const response = await page.goto(scopedPath, {
        waitUntil: "domcontentloaded",
      });
      assertStrictUiCspHeader(response, scopedPath);
      await markNoPageReloadSentinel(page, reloadSentinel);

      const statusCluster = getStreamStatusCluster(page);
      const liveTailList = page.getByRole("list", {
        name: "Live telemetry events",
      });

      // Event 1 arrived before the simulated transient drop.
      await expect(liveTailList).toContainText(event1Name);

      // Wait for native EventSource to attempt reconnection.
      await reconnectArrived.promise;
      await expect(statusCluster).toContainText("Reconnecting");

      // Produce missed events and a fleet update while the stream is disconnected.
      const missedEvent2Name = uniqueToken("stage.completed.missed");
      const missedEvent3Name = uniqueToken("checks.passed.missed");
      await ingestEvents(request, [
        buildTelemetryLogRecord({
          repo: REPO_ALPHA,
          agent,
          runId,
          event: missedEvent2Name,
          stage: "implementation",
        }),
        buildTelemetryLogRecord({
          repo: REPO_ALPHA,
          agent,
          runId,
          event: missedEvent3Name,
          stage: "review",
        }),
        buildHeartbeatLogRecord({
          repo: REPO_ALPHA,
          agent,
          runId,
          stage: "review",
          model: "gpt-5.3-codex",
        }),
      ]);

      await expect(liveTailList).not.toContainText(missedEvent2Name);
      await expect(liveTailList).not.toContainText(missedEvent3Name);

      // Release the reconnect request so it hits the real fabrica-telemetry-api server
      // and verify the wire Last-Event-ID header carries the captured initial sequence.
      releaseReconnect.resolve();
      expect(await lastEventIdCapture.nextLastEventId()).toBe(initialSeq);

      await expect(statusCluster).toContainText("Live");
      await expect(liveTailList).toContainText(missedEvent2Name);
      await expect(liveTailList).toContainText(missedEvent3Name);
      await expect(liveTailList.getByText(event1Name)).toHaveCount(1);

      const agentCard = page.getByRole("article", {
        name: `${agent} on ${REPO_ALPHA}`,
      });
      await expect(agentCard).toBeVisible();
      await expect(agentCard).toContainText("Stage 4 · Review");
      await expect(agentCard).toContainText("gpt-5.3-codex");

      // Confirm the reconnected live SSE stream continues delivering new events.
      const postReconnectEventName = uniqueToken("pr.opened.post-reconnect");
      await ingestEvents(request, [
        buildTelemetryLogRecord({
          repo: REPO_ALPHA,
          agent,
          runId,
          event: postReconnectEventName,
          stage: "review",
        }),
      ]);
      await expect(liveTailList).toContainText(postReconnectEventName);

      await assertNoPageReload(page, reloadSentinel);
      await assertZeroInlineStyleAttributes(page, "Last-Event-ID replay");
      await guards.assertClean("Last-Event-ID replay");
    } finally {
      await lastEventIdCapture.dispose();
    }
  });
});

test.describe("SSE stream.resync_required snapshot recovery", () => {
  test("executes scoped REST snapshot recovery on server stream.resync_required while preserving ?repo= filter", async ({
    page,
    request,
  }) => {
    const guards = await attachBrowserGuards(page);
    const resyncAgent = makeSyntheticBotAgent("sse-resync");
    const runId = uniqueToken("run-resync");
    const reloadSentinel = uniqueToken("sentinel");

    let scopedFleetResponses = 0;
    page.on("response", (resp) => {
      if (resp.status() !== 200) {
        return;
      }
      const url = new URL(resp.url());
      if (
        url.pathname === "/v1/fleet/agents" &&
        url.searchParams.get("repo") === REPO_ALPHA
      ) {
        scopedFleetResponses += 1;
      }
    });

    let sseRequestIndex = 0;
    const reconnectArrived = createDeferred();
    const releaseReconnect = createDeferred();
    const lastEventIdCapture = await captureSseLastEventIds(page);

    try {
      await page.route("**/v1/stream/events*", async (route) => {
        sseRequestIndex += 1;

        if (sseRequestIndex === 1) {
          // Seed an invalid non-numeric cursor so the real server responds with
          // `stream.resync_required` (`invalid_last_event_id`) on reconnect.
          await route.fulfill({
            status: 200,
            headers: {
              "content-type": "text/event-stream; charset=utf-8",
              "cache-control": "no-cache",
            },
            body: formatSsePayload(
              [
                {
                  id: "invalid-cursor-probe",
                  event: "stream.heartbeat",
                  data: JSON.stringify({
                    server_time: new Date().toISOString(),
                  }),
                },
              ],
              { retryMs: 150 },
            ),
          });
          return;
        }

        if (sseRequestIndex === 2) {
          reconnectArrived.resolve();
          await releaseReconnect.promise;
          await route.continue();
          return;
        }

        await route.continue();
      });

      const scopedPath = `/?repo=${encodeURIComponent(REPO_ALPHA)}`;
      const response = await page.goto(scopedPath, {
        waitUntil: "domcontentloaded",
      });
      assertStrictUiCspHeader(response, scopedPath);
      await expect(page.getByLabel("Repository", { exact: true })).toHaveValue(
        REPO_ALPHA,
      );
      await expect(
        page.getByRole("article", {
          name: `${AGENT_ALEJANDRO} on ${REPO_ALPHA}`,
        }),
      ).toBeVisible();
      await expect
        .poll(() => scopedFleetResponses, { timeout: 10_000 })
        .toBeGreaterThanOrEqual(1);
      await markNoPageReloadSentinel(page, reloadSentinel);

      await reconnectArrived.promise;

      const statusCluster = getStreamStatusCluster(page);
      await expect(statusCluster).toContainText("Reconnecting");

      // Ingest new fleet state across both repos while disconnected so recovery
      // must come from the REST snapshot triggered by `stream.resync_required`.
      await ingestEvents(request, [
        buildHeartbeatLogRecord({
          repo: REPO_ALPHA,
          agent: resyncAgent,
          runId,
          stage: "review",
          model: "gpt-5.3-codex",
        }),
        buildHeartbeatLogRecord({
          repo: REPO_BETA,
          agent: resyncAgent,
          runId,
          stage: "implementation",
          model: "claude-sonnet-4",
        }),
      ]);

      const alphaCard = page.getByRole("article", {
        name: `${resyncAgent} on ${REPO_ALPHA}`,
      });
      const betaCard = page.getByRole("article", {
        name: `${resyncAgent} on ${REPO_BETA}`,
      });
      await expect(alphaCard).toHaveCount(0);

      const fleetResponsesBeforeResync = scopedFleetResponses;
      releaseReconnect.resolve();
      expect(await lastEventIdCapture.nextLastEventId()).toBe(
        "invalid-cursor-probe",
      );

      await expect
        .poll(() => scopedFleetResponses, { timeout: 10_000 })
        .toBeGreaterThan(fleetResponsesBeforeResync);

      await expect(statusCluster).toContainText("Live");
      await expect(alphaCard).toBeVisible();
      await expect(alphaCard).toContainText("Stage 4 · Review");
      await expect(betaCard).toHaveCount(0);

      // Active ?repo= filter state must remain intact after snapshot recovery.
      await expect(page).toHaveURL(/[?&]repo=octo(%2F|\/)alpha/);
      await expect(page.getByLabel("Repository", { exact: true })).toHaveValue(
        REPO_ALPHA,
      );

      await assertNoPageReload(page, reloadSentinel);
      await assertZeroInlineStyleAttributes(
        page,
        "stream.resync_required server snapshot recovery",
      );
      await guards.assertClean(
        "stream.resync_required server snapshot recovery",
      );
    } finally {
      await lastEventIdCapture.dispose();
    }
  });

  test("handles replay_window_exceeded stream.resync_required frame on filtered /issues without losing filters", async ({
    page,
  }) => {
    const guards = await attachBrowserGuards(page);
    const reloadSentinel = uniqueToken("sentinel");

    let filteredIssuesResponses = 0;
    page.on("response", (resp) => {
      if (resp.status() !== 200) {
        return;
      }
      const url = new URL(resp.url());
      if (
        url.pathname === "/v1/issues" &&
        url.searchParams.get("repo") === REPO_ALPHA &&
        url.searchParams.get("status") === "merged"
      ) {
        filteredIssuesResponses += 1;
      }
    });

    let sseRequestIndex = 0;
    const releaseResyncFrame = createDeferred();

    await page.route("**/v1/stream/events*", async (route) => {
      sseRequestIndex += 1;
      if (sseRequestIndex === 1) {
        await releaseResyncFrame.promise;
        await route.fulfill({
          status: 200,
          headers: {
            "content-type": "text/event-stream; charset=utf-8",
            "cache-control": "no-cache",
          },
          body: formatSsePayload(
            [
              {
                event: "stream.resync_required",
                data: JSON.stringify({
                  reason: "replay_window_exceeded",
                  last_event_id: 1,
                  replay_window: 1000,
                }),
              },
            ],
            { retryMs: 150 },
          ),
        });
        return;
      }
      await route.continue();
    });

    const filteredIssuesPath = `/issues?repo=${encodeURIComponent(REPO_ALPHA)}&status=merged`;
    const response = await page.goto(filteredIssuesPath, {
      waitUntil: "domcontentloaded",
    });
    assertStrictUiCspHeader(response, filteredIssuesPath);

    await expect(
      page.getByRole("link", { name: `#${ISSUE_ALPHA_MERGED}` }),
    ).toBeVisible();
    await expect(
      page.getByRole("link", { name: `#${ISSUE_ALPHA_ACTIVE}` }),
    ).toHaveCount(0);

    await markNoPageReloadSentinel(page, reloadSentinel);
    const responsesBeforeResync = filteredIssuesResponses;

    releaseResyncFrame.resolve();

    await expect
      .poll(() => filteredIssuesResponses, { timeout: 10_000 })
      .toBeGreaterThan(responsesBeforeResync);

    await expect(getStreamStatusCluster(page)).toContainText("Live");
    await expect(page).toHaveURL(/\/issues\?.*repo=octo(%2F|\/)alpha/);
    await expect(page).toHaveURL(/[?&]status=merged/);
    await expect(page.getByLabel("Repository", { exact: true })).toHaveValue(
      REPO_ALPHA,
    );
    await expect(
      page.getByRole("link", { name: `#${ISSUE_ALPHA_MERGED}` }),
    ).toBeVisible();
    await expect(
      page.getByRole("link", { name: `#${ISSUE_ALPHA_ACTIVE}` }),
    ).toHaveCount(0);

    await assertNoPageReload(page, reloadSentinel);
    await assertZeroInlineStyleAttributes(
      page,
      "stream.resync_required replay_window_exceeded on /issues",
    );
    await guards.assertClean(
      "stream.resync_required replay_window_exceeded on /issues",
    );
  });
});

test.describe("SSE 3-failure degradation to REST polling and recovery", () => {
  test("degrades to Polling after 3 consecutive SSE failures, refreshes via REST polling, and recovers to Live on manual retry", async ({
    page,
    request,
  }) => {
    const guards = await attachBrowserGuards(page);
    const pollAgent = makeSyntheticBotAgent("sse-poll");
    const runId = uniqueToken("run-poll");
    const reloadSentinel = uniqueToken("sentinel");

    await page.clock.install();

    let failSse = true;
    let sseFailureCount = 0;
    let fleetSnapshotResponses = 0;

    page.on("response", (resp) => {
      if (resp.status() !== 200) {
        return;
      }
      const url = new URL(resp.url());
      if (url.pathname === "/v1/fleet/agents") {
        fleetSnapshotResponses += 1;
      }
    });

    await page.route("**/v1/stream/events*", async (route) => {
      if (failSse) {
        sseFailureCount += 1;
        await route.fulfill({
          status: 503,
          contentType: "text/event-stream",
          body: "",
        });
        return;
      }
      await route.continue();
    });

    const response = await page.goto("/", { waitUntil: "domcontentloaded" });
    assertStrictUiCspHeader(response, "/ (SSE degradation)");

    await expect(
      page.getByRole("heading", { level: 1, name: "Live Agent Fleet" }),
    ).toBeVisible();
    await markNoPageReloadSentinel(page, reloadSentinel);

    const statusCluster = getStreamStatusCluster(page);

    // Wait for failure #1 and visible Reconnecting indicator.
    await expect
      .poll(() => sseFailureCount, { timeout: 10_000 })
      .toBeGreaterThanOrEqual(1);
    await expect(statusCluster).toContainText("Reconnecting");

    // Advance deterministic fake clock across exponential backoff (1s -> 2s)
    // to drive consecutive failures #2 and #3 into Polling mode without sleeps.
    await expect
      .poll(
        async () => {
          if (sseFailureCount < 2) {
            await page.clock.fastForward(1_000);
          }
          return sseFailureCount;
        },
        { timeout: 10_000, intervals: [50, 100, 200] },
      )
      .toBeGreaterThanOrEqual(2);

    await expect
      .poll(
        async () => {
          const text = (await statusCluster.textContent()) ?? "";
          if (text.includes("Polling")) {
            return "polling";
          }
          await page.clock.fastForward(1_000);
          return text;
        },
        { timeout: 10_000, intervals: [50, 100, 200] },
      )
      .toBe("polling");

    expect(sseFailureCount).toBe(3);
    const retryButton = statusCluster.getByRole("button", { name: "Retry" });
    await expect(retryButton).toBeVisible();

    // Ingest a new active agent heartbeat while SSE is degraded into Polling mode.
    await ingestEvents(request, [
      buildHeartbeatLogRecord({
        repo: REPO_ALPHA,
        agent: pollAgent,
        runId,
        stage: "implementation",
        model: "claude-sonnet-4",
      }),
    ]);

    const pollAgentCard = page.getByRole("article", {
      name: `${pollAgent} on ${REPO_ALPHA}`,
    });
    await expect(pollAgentCard).toHaveCount(0);

    // Fast-forward past the 15s fast poll interval on / and verify REST refresh.
    const responsesBeforePoll = fleetSnapshotResponses;
    await expect
      .poll(
        async () => {
          if (await pollAgentCard.isVisible()) {
            return true;
          }
          await page.clock.fastForward(5_000);
          return pollAgentCard.isVisible();
        },
        { timeout: 10_000, intervals: [50, 100, 200] },
      )
      .toBe(true);

    expect(fleetSnapshotResponses).toBeGreaterThan(responsesBeforePoll);
    await expect(pollAgentCard).toContainText("Stage 3 · Implementation");
    await expect(statusCluster).toContainText("Polling");
    expect(sseFailureCount).toBe(3);

    // Re-enable SSE and recover back to Live via manual operator Retry.
    failSse = false;
    const consoleErrorCountBeforeRecovery = guards.consoleErrors.length;
    await retryButton.click();

    await expect(statusCluster).toContainText("Live");
    await expect(retryButton).toHaveCount(0);

    // Confirm recovered SSE connection streams new live events incrementally.
    const recoveredEventName = uniqueToken("stage.completed.recovered");
    await ingestEvents(request, [
      buildTelemetryLogRecord({
        repo: REPO_ALPHA,
        agent: pollAgent,
        runId,
        event: recoveredEventName,
        stage: "implementation",
      }),
    ]);

    const liveTailList = page.getByRole("list", {
      name: "Live telemetry events",
    });
    await expect(liveTailList).toContainText(recoveredEventName);
    expect(
      guards.consoleErrors.length,
      "Expected zero new console errors after recovering to Live SSE",
    ).toBe(consoleErrorCountBeforeRecovery);

    await assertNoPageReload(page, reloadSentinel);
    await assertZeroInlineStyleAttributes(page, "SSE degradation and recovery");
    await guards.assertClean("SSE degradation and recovery", {
      allowedConsoleErrors: [
        /Failed to load resource:.*503/i,
        /EventSource.*(503|Aborting)/i,
      ],
    });
  });
});
