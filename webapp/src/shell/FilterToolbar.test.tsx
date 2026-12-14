import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { MemoryRouter, useNavigate } from "react-router";
import type { NavigateFunction } from "react-router";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { components } from "../api/client";
import { FilterToolbar } from "./FilterToolbar";
import { ShellProvider } from "./ShellContext";

type HealthResponse = components["schemas"]["HealthResponse"];
type FleetAgentsResponse = components["schemas"]["FleetAgentsResponse"];

function stubShellFetch() {
  const health: HealthResponse = {
    status: "ok",
    storage_backend: "sqlite",
    schema_version: 1,
    repo_sync: [
      {
        repo: "timfpark/fabrica",
        last_synced_at: new Date().toISOString(),
      },
    ],
  };
  const fleet: FleetAgentsResponse = { agents: [] };

  return vi
    .spyOn(globalThis, "fetch")
    .mockImplementation((input: string | URL | Request) => {
      const url =
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.toString()
            : input.url;

      if (url.includes("/v1/health")) {
        return Promise.resolve(
          new Response(JSON.stringify(health), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      if (url.includes("/v1/fleet/agents")) {
        return Promise.resolve(
          new Response(JSON.stringify(fleet), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      return Promise.resolve(new Response("{}", { status: 404 }));
    });
}

function renderToolbar(
  initialEntries: ReadonlyArray<string>,
  initialIndex?: number,
) {
  let navigateRef: NavigateFunction | null = null;

  function NavigatorCapture() {
    navigateRef = useNavigate();
    return null;
  }

  const routerProps =
    initialIndex === undefined
      ? { initialEntries: [...initialEntries] }
      : { initialEntries: [...initialEntries], initialIndex };

  render(
    <MemoryRouter {...routerProps}>
      <ShellProvider streamStatus="live">
        <FilterToolbar />
        <NavigatorCapture />
      </ShellProvider>
    </MemoryRouter>,
  );

  return {
    navigate: (target: string | number): void => {
      if (navigateRef === null) {
        throw new Error("Router navigate function not captured");
      }
      const nav = navigateRef;
      act(() => {
        if (typeof target === "number") {
          void nav(target);
        } else {
          void nav(target);
        }
      });
    },
  };
}

describe("FilterToolbar URL navigation sync", () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("closes the custom editor, clears validation errors, and restores preset aria-pressed on back/forward navigation", async () => {
    stubShellFetch();
    const { navigate } = renderToolbar(
      [
        "/",
        "/?window=7d",
        "/?from=2026-12-10T00%3A00%3A00Z&to=2026-12-12T00%3A00%3A00Z",
      ],
      2,
    );

    await waitFor(() => {
      expect(
        screen.getByRole("option", { name: "timfpark/fabrica" }),
      ).toBeInTheDocument();
    });

    expect(screen.getByRole("button", { name: "Custom" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    expect(screen.getByLabelText("From")).toHaveValue("2026-12-10T00:00:00Z");
    expect(screen.getByLabelText("To")).toHaveValue("2026-12-12T00:00:00Z");

    fireEvent.change(screen.getByLabelText("From"), {
      target: { value: "invalid-timestamp" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Apply" }));
    expect(screen.getByRole("alert")).toHaveTextContent(/RFC 3339/);

    navigate(-1);

    expect(
      screen.queryByRole("form", { name: "Custom RFC 3339 time window" }),
    ).not.toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "7d" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    expect(screen.getByRole("button", { name: "24h" })).toHaveAttribute(
      "aria-pressed",
      "false",
    );
    expect(screen.getByRole("button", { name: "30d" })).toHaveAttribute(
      "aria-pressed",
      "false",
    );
    expect(screen.getByRole("button", { name: "Custom" })).toHaveAttribute(
      "aria-pressed",
      "false",
    );

    navigate(-1);

    expect(screen.getByRole("button", { name: "24h" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    expect(screen.getByRole("button", { name: "7d" })).toHaveAttribute(
      "aria-pressed",
      "false",
    );
    expect(screen.getByRole("button", { name: "Custom" })).toHaveAttribute(
      "aria-pressed",
      "false",
    );

    navigate(2);

    expect(
      screen.getByRole("form", { name: "Custom RFC 3339 time window" }),
    ).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(screen.getByLabelText("From")).toHaveValue("2026-12-10T00:00:00Z");
    expect(screen.getByLabelText("To")).toHaveValue("2026-12-12T00:00:00Z");
    expect(screen.getByRole("button", { name: "Custom" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    expect(screen.getByRole("button", { name: "24h" })).toHaveAttribute(
      "aria-pressed",
      "false",
    );
    expect(screen.getByRole("button", { name: "7d" })).toHaveAttribute(
      "aria-pressed",
      "false",
    );
  });

  it("opens and populates the custom editor when navigating from a preset URL to custom range URLs", async () => {
    stubShellFetch();
    const { navigate } = renderToolbar(["/?window=30d"]);

    await waitFor(() => {
      expect(
        screen.getByRole("option", { name: "timfpark/fabrica" }),
      ).toBeInTheDocument();
    });

    expect(screen.getByRole("button", { name: "30d" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    expect(
      screen.queryByRole("form", { name: "Custom RFC 3339 time window" }),
    ).not.toBeInTheDocument();

    navigate("/?from=2026-12-01T00%3A00%3A00Z&to=2026-12-03T12%3A30%3A00Z");

    expect(
      screen.getByRole("form", { name: "Custom RFC 3339 time window" }),
    ).toBeInTheDocument();
    expect(screen.getByLabelText("From")).toHaveValue("2026-12-01T00:00:00Z");
    expect(screen.getByLabelText("To")).toHaveValue("2026-12-03T12:30:00Z");
    expect(screen.getByRole("button", { name: "Custom" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    expect(screen.getByRole("button", { name: "30d" })).toHaveAttribute(
      "aria-pressed",
      "false",
    );

    navigate("/?from=2026-12-05T00%3A00%3A00Z&to=2026-12-06T00%3A00%3A00Z");

    expect(screen.getByLabelText("From")).toHaveValue("2026-12-05T00:00:00Z");
    expect(screen.getByLabelText("To")).toHaveValue("2026-12-06T00:00:00Z");

    navigate("/");

    expect(
      screen.queryByRole("form", { name: "Custom RFC 3339 time window" }),
    ).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "24h" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    expect(screen.getByRole("button", { name: "Custom" })).toHaveAttribute(
      "aria-pressed",
      "false",
    );
  });

  it("preserves open custom drafts when changing unrelated repo filter on the same preset window", async () => {
    stubShellFetch();
    renderToolbar(["/?window=7d"]);

    await waitFor(() => {
      expect(
        screen.getByRole("option", { name: "timfpark/fabrica" }),
      ).toBeInTheDocument();
    });

    fireEvent.click(screen.getByRole("button", { name: "Custom" }));
    fireEvent.change(screen.getByLabelText("From"), {
      target: { value: "2026-12-08T00:00:00Z" },
    });
    fireEvent.change(screen.getByLabelText("Repository"), {
      target: { value: "timfpark/fabrica" },
    });

    expect(
      screen.getByRole("form", { name: "Custom RFC 3339 time window" }),
    ).toBeInTheDocument();
    expect(screen.getByLabelText("From")).toHaveValue("2026-12-08T00:00:00Z");
  });
});
