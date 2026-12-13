import { afterEach, describe, expect, it, vi } from "vitest";
import { apiClient, type components } from "./client";

function assertRequest(input: RequestInfo | URL | undefined): Request {
  if (!(input instanceof Request)) {
    throw new Error(`Expected Request argument, received ${String(input)}`);
  }
  return input;
}

describe("apiClient", () => {
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("invokes GET /v1/health using same-origin paths and per-call globalThis.fetch", async () => {
    const payload: components["schemas"]["HealthResponse"] = {
      status: "ok",
      storage_backend: "sqlite",
      schema_version: 1,
      repo_sync: [],
    };
    const fetchStub = vi.fn<typeof fetch>().mockResolvedValue(
      new Response(JSON.stringify(payload), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      }),
    );
    vi.stubGlobal("fetch", fetchStub);

    const { data, error, response } = await apiClient.GET("/v1/health");

    expect(response.status).toBe(200);
    expect(error).toBeUndefined();
    expect(data).toEqual(payload);
    expect(fetchStub).toHaveBeenCalledTimes(1);

    const request = assertRequest(fetchStub.mock.calls[0]?.[0]);
    const parsed = new URL(request.url);
    expect(parsed.origin).toBe(window.location.origin);
    expect(parsed.pathname).toBe("/v1/health");
    expect(request.method).toBe("GET");
  });

  it("resolves globalThis.fetch dynamically on each call after module import", async () => {
    const firstFetch = vi.fn<typeof fetch>().mockResolvedValue(
      new Response(
        JSON.stringify({
          status: "ok",
          storage_backend: "sqlite",
          schema_version: 1,
          repo_sync: [],
        } satisfies components["schemas"]["HealthResponse"]),
        { status: 200, headers: { "Content-Type": "application/json" } },
      ),
    );
    vi.stubGlobal("fetch", firstFetch);
    const first = await apiClient.GET("/v1/health");

    const secondFetch = vi.fn<typeof fetch>().mockResolvedValue(
      new Response(
        JSON.stringify({
          status: "degraded",
          storage_backend: "postgres",
          schema_version: 2,
          repo_sync: [],
        } satisfies components["schemas"]["HealthResponse"]),
        { status: 200, headers: { "Content-Type": "application/json" } },
      ),
    );
    vi.stubGlobal("fetch", secondFetch);
    const second = await apiClient.GET("/v1/health");

    expect(firstFetch).toHaveBeenCalledTimes(1);
    expect(secondFetch).toHaveBeenCalledTimes(1);
    expect(first.data?.storage_backend).toBe("sqlite");
    expect(second.data?.storage_backend).toBe("postgres");
  });

  it("percent-encodes [bot] path params and serializes query params", async () => {
    const fetchStub = vi.fn<typeof fetch>().mockResolvedValue(
      new Response(
        JSON.stringify({
          error: "bad_request",
          message: "Invalid query parameter",
        } satisfies components["schemas"]["ApiErrorResponse"]),
        {
          status: 400,
          headers: { "Content-Type": "application/json" },
        },
      ),
    );
    vi.stubGlobal("fetch", fetchStub);

    const { data, error, response } = await apiClient.GET(
      "/v1/agents/{agent}/activity",
      {
        params: {
          path: { agent: "octo-agent-alejandro[bot]" },
          query: { repo: "octo/demo" },
        },
      },
    );

    expect(response.status).toBe(400);
    expect(data).toBeUndefined();
    expect(error).toEqual({
      error: "bad_request",
      message: "Invalid query parameter",
    });

    const request = assertRequest(fetchStub.mock.calls[0]?.[0]);
    const parsed = new URL(request.url);
    expect(parsed.pathname).toBe(
      "/v1/agents/octo-agent-alejandro%5Bbot%5D/activity",
    );
    expect(parsed.searchParams.get("repo")).toBe("octo/demo");
  });
});
