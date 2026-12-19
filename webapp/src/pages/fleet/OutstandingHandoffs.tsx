import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import type { RefObject } from "react";
import { Link } from "react-router";
import { apiClient } from "../../api/client";
import type { components } from "../../api/client";
import { StateNotice } from "../../components";
import { isValidRepoSlug } from "../../lib/githubLinks";
import { buildOutstandingIssuesPath } from "../../lib/routes";
import styles from "./FleetAgentCard.module.css";
import { FleetEscalation } from "./FleetEscalation";
import type { FleetAgentView } from "./fleetHelpers";

type Page = components["schemas"]["FleetEscalationPage"];

interface HandoffState {
  readonly entry: FleetAgentView;
  readonly page: Page | null;
  readonly error: string | null;
  readonly loading: boolean;
}

interface OutstandingHandoffsProps {
  readonly entry: FleetAgentView;
  readonly count: number;
  readonly agentLink: RefObject<HTMLAnchorElement | null>;
  readonly searchParams: URLSearchParams;
}

export function OutstandingHandoffs({
  entry,
  count,
  agentLink,
  searchParams,
}: OutstandingHandoffsProps) {
  const id = useId();
  const disclosure = useRef<HTMLDivElement>(null);
  const toggle = useRef<HTMLButtonElement>(null);
  const [expanded, setExpanded] = useState(false);
  const [state, setState] = useState<HandoffState | null>(null);
  const requestSeq = useRef(0);
  const active = useRef(false);
  const { repo, agent } = entry;

  useLayoutEffect(() => {
    const container = disclosure.current;
    const fallback = agentLink.current;
    return () => {
      if (container?.contains(document.activeElement)) {
        fallback?.focus();
      }
    };
  }, [agentLink]);

  const load = useCallback(
    async (previous: Page | null) => {
      const seq = ++requestSeq.current;
      const cursor = previous?.next_cursor;
      let page = previous;
      let error = null;
      try {
        const query = { repo: entry.repo, agent: entry.agent, limit: 5 };
        let result = await apiClient.GET("/v1/fleet/escalations", {
          params: { query: cursor ? { ...query, cursor } : query },
        });
        if (!active.current || requestSeq.current !== seq) return;
        // A cursor reads the live projection, not a frozen snapshot.
        if (
          previous &&
          result.data &&
          (result.data.total !== previous.total ||
            result.data.issue_count !== previous.issue_count)
        ) {
          page = null;
          result = await apiClient.GET("/v1/fleet/escalations", {
            params: { query },
          });
        }
        if (result.data) {
          page = page
            ? { ...result.data, items: [...page.items, ...result.data.items] }
            : result.data;
        } else {
          if (result.response.status === 404) page = null;
          error = `Unable to load handoffs (HTTP ${result.response.status})`;
        }
      } catch {
        error = "Unable to reach /v1/fleet/escalations telemetry endpoint";
      }
      if (!active.current || requestSeq.current !== seq) return;
      setState({ entry, page, error, loading: false });
    },
    [entry],
  );

  // FleetPage replaces this entry on shell snapshots and matching fleet.updated
  // frames, but preserves its identity for other agents and live tail events.
  useEffect(() => {
    if (!expanded) return undefined;
    active.current = true;
    void load(null);
    return () => {
      active.current = false;
      requestSeq.current += 1;
    };
  }, [expanded, load]);

  const current = state?.entry === entry ? state : null;
  const page = current?.page ?? null;
  const total = page?.total ?? count;
  function requestPage() {
    toggle.current?.focus();
    setState({ entry, page, error: null, loading: true });
    void load(page);
  }
  return (
    <div ref={disclosure} className={styles["handoffs"]}>
      <button
        type="button"
        ref={toggle}
        className={styles["handoffButton"]}
        aria-expanded={expanded}
        aria-controls={id}
        onClick={() => {
          setState(null);
          setExpanded(!expanded);
        }}
      >
        {expanded ? "Hide" : "Show"} {total} outstanding{" "}
        {total === 1 ? "handoff" : "handoffs"}
      </button>
      <div id={id} hidden={!expanded}>
        {page && (
          <>
            <p>
              {page.total} total · {page.issue_count} with an issue
              {page.issue_count > 0 && isValidRepoSlug(repo) ? (
                <>
                  {" · "}
                  <Link
                    to={buildOutstandingIssuesPath(repo, agent, searchParams)}
                  >
                    View outstanding issues only (filters apply)
                  </Link>
                </>
              ) : null}
            </p>
            {page.items.length === 0 ? (
              <StateNotice kind="empty" title="No outstanding handoffs" />
            ) : (
              <ol
                className={styles["handoffList"]}
                aria-label="Outstanding handoffs"
              >
                {page.items.map((item) => (
                  <li key={item.event_id}>
                    <FleetEscalation entry={entry} summary={item} />
                  </li>
                ))}
              </ol>
            )}
          </>
        )}
        {current?.error ? (
          <StateNotice
            kind="error"
            title="Unable to load outstanding handoffs"
            description={current.error}
            onRetry={requestPage}
          />
        ) : expanded && (!current || current.loading) ? (
          <StateNotice kind="loading" title="Loading outstanding handoffs" />
        ) : page?.next_cursor ? (
          <button
            type="button"
            className={styles["handoffButton"]}
            onClick={requestPage}
          >
            Load more handoffs
          </button>
        ) : null}
      </div>
    </div>
  );
}
