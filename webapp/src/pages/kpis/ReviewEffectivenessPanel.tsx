import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { apiClient } from "../../api/client";
import {
  DataTable,
  dataTableClasses,
  Panel,
  StateNotice,
} from "../../components";
import { formatDurationMs, formatPercent } from "../../lib/format";
import { useShell } from "../../shell/ShellContext";
import {
  computeReviewDispositions,
  formatInteger,
  formatReworkRounds,
  sortReviewEffectivenessGroups,
} from "./kpiHelpers";
import type { ReviewsEffectivenessResponse } from "./kpiHelpers";
import styles from "./BaselinesPanels.module.css";

async function fetchReviewsEffectiveness(
  repo: string | null,
  agent: string | null,
  from: string,
  to: string,
): Promise<{
  readonly data: ReviewsEffectivenessResponse | null;
  readonly error: string | null;
}> {
  const query: { repo?: string; agent?: string; from?: string; to?: string } = {
    from,
    to,
  };
  if (repo !== null) {
    query.repo = repo;
  }
  if (agent !== null) {
    query.agent = agent;
  }

  try {
    const result = await apiClient.GET("/v1/reviews/effectiveness", {
      params: { query },
    });
    if (result.data !== undefined) {
      return { data: result.data, error: null };
    }
    return {
      data: null,
      error: `Unable to load review effectiveness (HTTP ${result.response.status})`,
    };
  } catch {
    return {
      data: null,
      error: "Unable to reach /v1/reviews/effectiveness telemetry endpoint",
    };
  }
}

function TwoLineCell({
  primary,
  secondary,
  primaryClass,
  secondaryClass,
}: {
  readonly primary: string;
  readonly secondary: string;
  readonly primaryClass: string | undefined;
  readonly secondaryClass: string | undefined;
}) {
  return (
    <span className={styles["cellStack"]}>
      <span className={primaryClass}>{primary}</span>
      <span className={secondaryClass}>{secondary}</span>
    </span>
  );
}

export function ReviewEffectivenessPanel() {
  const { filters, getTimeBounds, subscribeToRefresh } = useShell();

  const [response, setResponse] = useState<ReviewsEffectivenessResponse | null>(
    null,
  );
  const [error, setError] = useState<string | null>(null);
  const [isLoading, setIsLoading] = useState<boolean>(true);

  const activeRef = useRef<boolean>(true);
  const requestSeqRef = useRef<number>(0);

  const loadData = useCallback((): Promise<void> => {
    const requestSeq = requestSeqRef.current + 1;
    requestSeqRef.current = requestSeq;
    const { from, to } = getTimeBounds();

    return fetchReviewsEffectiveness(
      filters.repo,
      filters.agent,
      from,
      to,
    ).then((result) => {
      if (!activeRef.current || requestSeqRef.current !== requestSeq) {
        return;
      }
      if (result.data !== null) {
        setResponse(result.data);
      }
      setError(result.error);
      setIsLoading(false);
    });
  }, [filters.repo, filters.agent, getTimeBounds]);

  useEffect(() => {
    activeRef.current = true;
    void loadData();
    return () => {
      activeRef.current = false;
    };
  }, [loadData]);

  useEffect(() => {
    return subscribeToRefresh((reason) => {
      if (reason === "initial" || reason === "scope_change") {
        return;
      }
      void loadData();
    });
  }, [subscribeToRefresh, loadData]);

  const handleRetry = useCallback(() => {
    setIsLoading(true);
    void loadData();
  }, [loadData]);

  const sortedGroups = useMemo(
    () =>
      response !== null ? sortReviewEffectivenessGroups(response.groups) : [],
    [response],
  );

  return (
    <Panel
      title="Review Effectiveness & Cross-Model Calibration"
      subtitle="Peer review outcomes grouped by (author_model, reviewer_model) across Stage 4/5 cycles"
      flush
    >
      {isLoading && response === null ? (
        <div className={styles["noticePad"]}>
          <StateNotice
            kind="loading"
            title="Loading review effectiveness"
            description="Fetching cross-model calibration metrics from /v1/reviews/effectiveness."
          />
        </div>
      ) : error !== null && response === null ? (
        <div className={styles["noticePad"]}>
          <StateNotice
            kind="error"
            title="Unable to load review effectiveness"
            description={error}
            onRetry={handleRetry}
          />
        </div>
      ) : (
        <>
          {error !== null ? (
            <div className={styles["noticePad"]}>
              <StateNotice
                kind="error"
                title="Review effectiveness refresh failed"
                description={error}
                onRetry={handleRetry}
              />
            </div>
          ) : null}

          {sortedGroups.length === 0 ? (
            <div className={styles["noticePad"]}>
              <StateNotice
                kind="empty"
                title="No peer review calibration data"
                description="No Stage 4 peer reviews were recorded for this repository, agent, and time window."
              />
            </div>
          ) : (
            <DataTable caption="Peer review effectiveness grouped by author model and reviewer model">
              <thead>
                <tr>
                  <th scope="col">Author / Reviewer model</th>
                  <th scope="col" className={dataTableClasses.numeric}>
                    Reviews
                  </th>
                  <th scope="col" className={dataTableClasses.numeric}>
                    Findings
                  </th>
                  <th scope="col" className={dataTableClasses.numeric}>
                    Fixed
                  </th>
                  <th scope="col" className={dataTableClasses.numeric}>
                    Disputed
                  </th>
                  <th scope="col" className={dataTableClasses.numeric}>
                    Deferred
                  </th>
                  <th scope="col" className={dataTableClasses.numeric}>
                    First-pass approval
                  </th>
                  <th scope="col" className={dataTableClasses.numeric}>
                    Rework rounds
                  </th>
                  <th scope="col" className={dataTableClasses.numeric}>
                    Review queue wait (p50 / p90)
                  </th>
                </tr>
              </thead>
              <tbody>
                {sortedGroups.map((group) => {
                  const dispositions = computeReviewDispositions(group);
                  return (
                    <tr key={`${group.author_model}\0${group.reviewer_model}`}>
                      <td>
                        <TwoLineCell
                          primary={group.author_model}
                          secondary={`reviewed by ${group.reviewer_model}`}
                          primaryClass={styles["modelPrimary"]}
                          secondaryClass={styles["modelSecondary"]}
                        />
                      </td>
                      <td className={dataTableClasses.numeric}>
                        {formatInteger(group.review_count)}
                      </td>
                      <td className={dataTableClasses.numeric}>
                        <TwoLineCell
                          primary={formatInteger(dispositions.totalFindings)}
                          secondary={`${formatInteger(group.blocking_findings)}B / ${formatInteger(group.non_blocking_findings)}NB`}
                          primaryClass={styles["cellPrimary"]}
                          secondaryClass={styles["cellSecondary"]}
                        />
                      </td>
                      <td className={dataTableClasses.numeric}>
                        <TwoLineCell
                          primary={formatPercent(dispositions.fixedRate)}
                          secondary={formatInteger(group.fixed_count)}
                          primaryClass={styles["cellPrimary"]}
                          secondaryClass={styles["cellSecondary"]}
                        />
                      </td>
                      <td className={dataTableClasses.numeric}>
                        <TwoLineCell
                          primary={formatPercent(dispositions.disputedRate)}
                          secondary={formatInteger(group.disputed_count)}
                          primaryClass={styles["cellPrimary"]}
                          secondaryClass={styles["cellSecondary"]}
                        />
                      </td>
                      <td className={dataTableClasses.numeric}>
                        <TwoLineCell
                          primary={formatPercent(dispositions.deferredRate)}
                          secondary={formatInteger(group.deferred_count)}
                          primaryClass={styles["cellPrimary"]}
                          secondaryClass={styles["cellSecondary"]}
                        />
                      </td>
                      <td className={dataTableClasses.numeric}>
                        {formatPercent(group.first_pass_approval_rate)}
                      </td>
                      <td className={dataTableClasses.numeric}>
                        {formatReworkRounds(group.mean_rework_rounds)}
                      </td>
                      <td className={dataTableClasses.numeric}>
                        <TwoLineCell
                          primary={`${formatDurationMs(group.review_queue_wait_ms.p50_ms)} / ${formatDurationMs(group.review_queue_wait_ms.p90_ms)}`}
                          secondary={`n=${formatInteger(group.review_queue_wait_ms.count)}`}
                          primaryClass={styles["cellPrimary"]}
                          secondaryClass={styles["cellSecondary"]}
                        />
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </DataTable>
          )}
        </>
      )}
    </Panel>
  );
}
