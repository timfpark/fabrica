import { useCallback, useState } from "react";
import { Link } from "react-router";
import { apiClient } from "../../api/client";
import type { components } from "../../api/client";
import { ExternalGitHubLink, StateNotice } from "../../components";
import { formatCompactUtc } from "../../lib/format";
import { isPositiveInteger, isValidRepoSlug } from "../../lib/githubLinks";
import { buildIssuePath } from "../../lib/routes";
import { useShell } from "../../shell/ShellContext";
import type { TrendBucket, TrendScope } from "./ThroughputPanel";
import { useTrendRead } from "./useTrendRead";
import styles from "./KpisPage.module.css";

export type ContributorScope = TrendScope & {
  bucket: TrendBucket;
  rolling?: string;
  sample_from: string;
  sample_to: string;
  revision: string;
};
type Kind = components["schemas"]["ActiveSamples"];
type Contributor = components["schemas"]["ActiveContributor"];

function Evidence({ item }: { item: Contributor }) {
  const { searchParams } = useShell();
  const { repo, issue_number: issue, pr_number: pr } = item;
  return (
    <li>
      {repo}{" "}
      {pr != null && (
        <ExternalGitHubLink target={{ kind: "pr", repo, number: pr }} />
      )}{" "}
      {isPositiveInteger(issue) && isValidRepoSlug(repo) ? (
        <Link to={buildIssuePath(issue, repo, searchParams)}>
          Issue #{issue}
        </Link>
      ) : (
        "No linked trace"
      )}
      {" · "}
      {item.kind === "merge" ? (
        <>
          {item.merger} ·{" "}
          {item.merged_at
            ? formatCompactUtc(item.merged_at)
            : "Undated (scope-wide)"}
          {!item.owner && " · Unknown author"}
          {item.untracked && " · Untracked"}
        </>
      ) : (
        <>
          {item.agent} ({item.reviewer ? "reviewer" : "author"}) ·{" "}
          {item.start_ms == null
            ? "Missing start"
            : formatCompactUtc(new Date(item.start_ms).toISOString())}
          {" – "}
          {formatCompactUtc(new Date(item.end_ms).toISOString())}
        </>
      )}
    </li>
  );
}

function ContributorPage({
  scope,
  kind,
  cursor,
  onNext,
}: {
  scope: ContributorScope;
  kind: Kind;
  cursor: string | null;
  onNext: (cursor: string) => void;
}) {
  const read = useCallback(
    () =>
      apiClient.GET("/v1/kpis/active-throughput", {
        params: {
          query: { ...scope, samples: kind, ...(cursor && { cursor }) },
        },
      }),
    [scope, kind, cursor],
  );
  const { data, error, retry } = useTrendRead(read);
  if (error)
    return (
      <StateNotice
        kind="error"
        title="Unable to load contributors"
        description={`${error}. If evidence changed, reopen contributors from a refreshed chart.`}
        onRetry={retry}
      />
    );
  if (!data) return <StateNotice kind="loading" title="Loading contributors" />;
  if (data.truncated || data.revision !== scope.revision) {
    return (
      <StateNotice
        kind="error"
        title="Evidence changed"
        description="Reopen contributors from a refreshed chart."
      />
    );
  }
  const next = data.next_cursor;
  return (
    <>
      {data.contributors.length === 0 ? (
        <StateNotice kind="empty" title="No contributors in this selection" />
      ) : (
        <ul>
          {data.contributors.map((item, index) => (
            <Evidence key={index} item={item} />
          ))}
        </ul>
      )}
      {next && (
        <button
          type="button"
          className={styles["unitButton"]}
          onClick={() => onNext(next)}
        >
          Next contributors
        </button>
      )}
    </>
  );
}

export function ProductivityContributors({
  scope,
  onClose,
}: {
  scope: ContributorScope;
  onClose: () => void;
}) {
  const [kind, setKind] = useState<Kind>("merges");
  const [cursor, setCursor] = useState<string | null>(null);
  return (
    <section
      aria-label="Productivity contributors"
      className={styles["scopeNote"]}
    >
      <div className={styles["bandHeader"]}>
        <strong>
          Pinned contributors · {formatCompactUtc(scope.sample_from)} –{" "}
          {formatCompactUtc(scope.sample_to)}
        </strong>
        <button
          type="button"
          className={styles["unitButton"]}
          onClick={onClose}
        >
          Close contributors
        </button>
      </div>
      {(["merges", "activity", "exclusions"] as const).map((value) => (
        <button
          key={value}
          type="button"
          className={styles["unitButton"]}
          aria-pressed={kind === value}
          onClick={() => {
            setKind(value);
            setCursor(null);
          }}
        >
          {value}
        </button>
      ))}
      {kind === "activity" && (
        <p>Clipped intervals before combining overlaps. Do not add them.</p>
      )}
      <ContributorPage
        key={`${kind}:${cursor}`}
        scope={scope}
        kind={kind}
        cursor={cursor}
        onNext={setCursor}
      />
    </section>
  );
}
