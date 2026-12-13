import { describe, expect, it } from "vitest";
import {
  isValidRfc3339,
  parseFilterState,
  resolveTimeBounds,
  serializeFilterState,
} from "./filters";
import { buildAgentPath, buildIssuePath, buildTabHref } from "./routes";

describe("URL filter state and route helpers", () => {
  it("parses default and preset time windows alongside repo and agent filters", () => {
    expect(parseFilterState(new URLSearchParams())).toEqual({
      repo: null,
      agent: null,
      window: "24h",
      from: null,
      to: null,
    });

    expect(
      parseFilterState(
        new URLSearchParams(
          "repo=timfpark/fabrica&agent=octo-agent-alejandro%5Bbot%5D&window=7d",
        ),
      ),
    ).toEqual({
      repo: "timfpark/fabrica",
      agent: "octo-agent-alejandro[bot]",
      window: "7d",
      from: null,
      to: null,
    });
  });

  it("parses and validates custom RFC 3339 from/to bounds and rejects reversed or malformed bounds", () => {
    expect(isValidRfc3339("2026-12-12T00:00:00Z")).toBe(true);
    expect(isValidRfc3339("2026-12-12T00:00:00+02:00")).toBe(true);
    expect(isValidRfc3339("2026-12-12")).toBe(false);
    expect(isValidRfc3339("not-a-timestamp")).toBe(false);

    const custom = parseFilterState(
      new URLSearchParams("from=2026-12-10T00:00:00Z&to=2026-12-12T00:00:00Z"),
    );
    expect(custom.window).toBe("custom");
    expect(resolveTimeBounds(custom)).toEqual({
      from: "2026-12-10T00:00:00Z",
      to: "2026-12-12T00:00:00Z",
    });

    const reversed = parseFilterState(
      new URLSearchParams("from=2026-12-12T00:00:00Z&to=2026-12-10T00:00:00Z"),
    );
    expect(reversed.window).toBe("24h");
    expect(reversed.from).toBeNull();
    expect(reversed.to).toBeNull();
  });

  it("serializes filters while preserving unrelated route params and omitting default 24h", () => {
    const base = new URLSearchParams("status=merged&role=author");
    const serialized = serializeFilterState(
      {
        repo: "timfpark/fabrica",
        agent: "octo-agent-alejandro[bot]",
        window: "30d",
        from: null,
        to: null,
      },
      base,
    );

    expect(serialized.get("status")).toBe("merged");
    expect(serialized.get("role")).toBe("author");
    expect(serialized.get("repo")).toBe("timfpark/fabrica");
    expect(serialized.get("agent")).toBe("octo-agent-alejandro[bot]");
    expect(serialized.get("window")).toBe("30d");

    const resetDefault = serializeFilterState(
      {
        repo: null,
        agent: null,
        window: "24h",
        from: null,
        to: null,
      },
      serialized,
    );
    expect(resetDefault.get("repo")).toBeNull();
    expect(resetDefault.get("agent")).toBeNull();
    expect(resetDefault.get("window")).toBeNull();
    expect(resetDefault.get("status")).toBe("merged");
  });

  it("percent-encodes [bot] agent routes and builds deep links", () => {
    expect(buildAgentPath("octo-agent-alejandro[bot]")).toBe(
      "/agents/octo-agent-alejandro%5Bbot%5D",
    );
    expect(
      buildAgentPath(
        "octo-agent-alejandro[bot]",
        new URLSearchParams("repo=timfpark/fabrica&window=7d"),
      ),
    ).toBe(
      "/agents/octo-agent-alejandro%5Bbot%5D?repo=timfpark%2Ffabrica&window=7d",
    );
    expect(buildIssuePath(42, "timfpark/fabrica")).toBe(
      "/issues/42?repo=timfpark%2Ffabrica",
    );
    expect(buildIssuePath(42, "javascript:alert(1)")).toBe("/issues/42");

    const params = new URLSearchParams(
      "repo=timfpark/fabrica&agent=octo-agent-alejandro%5Bbot%5D&window=7d",
    );
    expect(buildTabHref("/kpis", params)).toBe(
      "/kpis?repo=timfpark%2Ffabrica&agent=octo-agent-alejandro%5Bbot%5D&window=7d",
    );
    expect(buildTabHref("/backlog", params)).toBe(
      "/backlog?repo=timfpark%2Ffabrica&window=7d",
    );
  });
});
