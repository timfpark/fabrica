import { render, screen } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { describe, expect, it } from "vitest";
import { App } from "./App";

describe("App shell", () => {
  it("renders the placeholder observability shell", () => {
    render(
      <MemoryRouter initialEntries={["/"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      screen.getByRole("heading", { name: "Fabrica Observability" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "Fabrica" })).toHaveAttribute(
      "href",
      "/",
    );
  });
});
