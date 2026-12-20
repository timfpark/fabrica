import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { ExternalGitHubLink } from "../components/ExternalGitHubLink";
import {
  buildGitHubIssueUrl,
  buildGitHubPullRequestUrl,
  buildGitHubRepoUrl,
  isPositiveInteger,
  isValidRepoSlug,
} from "./githubLinks";

describe("githubLinks validation and XSS protection", () => {
  it("constructs GitHub URLs for valid owner/repo slugs and positive integers", () => {
    expect(isValidRepoSlug("timfpark/fabrica")).toBe(true);
    expect(isValidRepoSlug("octo_org.1/my-repo_2.0")).toBe(true);
    expect(buildGitHubRepoUrl("timfpark/fabrica")).toBe(
      "https://github.com/timfpark/fabrica",
    );
    expect(buildGitHubIssueUrl("timfpark/fabrica", 146)).toBe(
      "https://github.com/timfpark/fabrica/issues/146",
    );
    expect(buildGitHubPullRequestUrl("timfpark/fabrica", 188)).toBe(
      "https://github.com/timfpark/fabrica/pull/188",
    );
  });

  it("rejects XSS schemes, raw URLs, path traversal, and malformed repo slugs", () => {
    const invalidRepos = [
      "javascript:alert(1)",
      "javascript:alert(1)/foo",
      "data:text/html,<script>alert(1)</script>",
      "https://github.com/timfpark/fabrica",
      "../etc",
      "timfpark/..",
      "./fabrica",
      "timfpark/fabrica/extra",
      "timfpark/fabrica?tab=readme",
      "timfpark/fabrica#top",
      "timfpark/fabrica<script>",
      "only-one-segment",
      "",
    ];

    for (const repo of invalidRepos) {
      expect(isValidRepoSlug(repo)).toBe(false);
      expect(buildGitHubRepoUrl(repo)).toBeNull();
      expect(buildGitHubIssueUrl(repo, 42)).toBeNull();
      expect(buildGitHubPullRequestUrl(repo, 42)).toBeNull();
    }
  });

  it("rejects non-positive and non-integer issue or PR numbers", () => {
    const invalidNumbers = [
      0,
      -1,
      -42,
      1.5,
      Number.NaN,
      Number.POSITIVE_INFINITY,
    ];
    for (const num of invalidNumbers) {
      expect(isPositiveInteger(num)).toBe(false);
      expect(buildGitHubIssueUrl("timfpark/fabrica", num)).toBeNull();
      expect(buildGitHubPullRequestUrl("timfpark/fabrica", num)).toBeNull();
    }
  });

  it("renders ExternalGitHubLink with noopener noreferrer for valid targets and plain text fallback for invalid targets", () => {
    const { rerender, container } = render(
      <ExternalGitHubLink
        target={{ kind: "issue", repo: "timfpark/fabrica", number: 146 }}
      >
        timfpark/fabrica#146
      </ExternalGitHubLink>,
    );

    const link = screen.getByRole("link", { name: "timfpark/fabrica#146" });
    expect(link).toHaveAttribute(
      "href",
      "https://github.com/timfpark/fabrica/issues/146",
    );
    expect(link).toHaveAttribute("target", "_blank");
    expect(link).toHaveAttribute("rel", "noopener noreferrer");

    rerender(
      <ExternalGitHubLink
        target={{ kind: "issue", repo: "javascript:alert(1)", number: 1 }}
      >
        untrusted
      </ExternalGitHubLink>,
    );

    expect(screen.queryByRole("link")).not.toBeInTheDocument();
    expect(screen.getByText("untrusted")).toBeInTheDocument();
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });
});
