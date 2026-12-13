import type { ReactNode } from "react";
import { cx } from "../lib/cx";
import {
  buildGitHubIssueUrl,
  buildGitHubPullRequestUrl,
  buildGitHubRepoUrl,
  EXTERNAL_LINK_ATTRS,
} from "../lib/githubLinks";
import styles from "./ExternalGitHubLink.module.css";

export type ExternalGitHubTarget =
  | { readonly kind: "repo"; readonly repo: string }
  | { readonly kind: "issue"; readonly repo: string; readonly number: number }
  | { readonly kind: "pr"; readonly repo: string; readonly number: number };

export interface ExternalGitHubLinkProps {
  readonly target: ExternalGitHubTarget;
  readonly children?: ReactNode;
  readonly className?: string;
}

function resolveTargetUrl(target: ExternalGitHubTarget): string | null {
  if (target.kind === "repo") {
    return buildGitHubRepoUrl(target.repo);
  }
  if (target.kind === "issue") {
    return buildGitHubIssueUrl(target.repo, target.number);
  }
  return buildGitHubPullRequestUrl(target.repo, target.number);
}

function defaultLabel(target: ExternalGitHubTarget): string {
  if (target.kind === "repo") {
    return target.repo;
  }
  if (target.kind === "issue") {
    return `#${target.number}`;
  }
  return `PR #${target.number}`;
}

export function ExternalGitHubLink({
  target,
  children,
  className,
}: ExternalGitHubLinkProps) {
  const href = resolveTargetUrl(target);
  const label = children ?? defaultLabel(target);

  if (href === null) {
    return <span className={cx(styles["fallback"], className)}>{label}</span>;
  }

  return (
    <a
      href={href}
      target={EXTERNAL_LINK_ATTRS.target}
      rel={EXTERNAL_LINK_ATTRS.rel}
      className={cx(styles["link"], className)}
    >
      {label}
    </a>
  );
}
