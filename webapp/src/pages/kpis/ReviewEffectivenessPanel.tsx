import { useMemo } from "react";
import { apiClient } from "../../api/client";
import { formatWindowScopeBadge } from "../../charts/throughputGeometry";
import {
  DataTable,
  dataTableClasses,
  Panel,
  StateNotice,
} from "../../components";
import { formatDurationMs, formatPercent } from "../../lib/format";
import { useScopedSnapshot } from "../../lib/useScopedSnapshot";
import { useShell } from "../../shell/ShellContext";
import {
  buildKpisQuery,
  buildKpisScopeKey,
  computeReviewDispositions,
  formatInteger,
  formatReworkRounds,
  kpiSnapshot,
  sortReviewEffectivenessGroups,
} from "./kpiHelpers";
import styles from "./BaselinesPanels.module.css";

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

function DispositionCell({
  label,
  rate,
  count,
  noFindingsToDisposition,
}: {
  readonly label: string;
  readonly rate: number | null;
  readonly count: number;
  readonly noFindingsToDisposition: boolean;
}) {
  if (noFindingsToDisposition) {
    return (
      <span
        className={styles["cellStack"]}
        title={`${label}: not applicable because no findings were raised in this window`}
      >
        <span className={styles["cellNotApplicable"]}>n/a</span>
        <span className={styles["cellSecondary"]}>No findings</span>
      </span>
    );
  }
  return (
    <TwoLineCell
      primary={formatPercent(rate)}
      secondary={formatInteger(count)}
      primaryClass={styles["cellPrimary"]}
      secondaryClass={styles["cellSecondary"]}
    />
  );
}

export function ReviewEffectivenessPanel() {
  const { filters, getTimeBounds, subscribeToRefresh } = useShell();

  const {
    data: activeResponse,
    errorMessage: activeError,
    isLoading,
    retry: handleRetry,
  } = useScopedSnapshot({
    scopeKey: buildKpisScopeKey(filters),
    subscribeToRefresh,
    networkErrorMessage:
      "Unable to reach /v1/reviews/effectiveness telemetry endpoint",
    load: async () => {
      const result = await apiClient.GET("/v1/reviews/effectiveness", {
        params: { query: buildKpisQuery(filters, getTimeBounds()) },
      });
      return kpiSnapshot(result, "review effectiveness");
    },
  });

  const sortedGroups = useMemo(
    () =>
      activeResponse !== null
        ? sortReviewEffectivenessGroups(activeResponse.groups)
        : [],
    [activeResponse],
  );
  const windowScopeBadge = useMemo(
    () => formatWindowScopeBadge(filters),
    [filters],
  );

  return (
    <Panel
      title="Review Effectiveness & Cross-Model Calibration"
      subtitle="Peer review outcomes from review.submitted events within the selected time window, grouped by (author_model, reviewer_model) across Stage 4/5 cycles"
      actions={
        <span
          className={styles["windowBadge"]}
          data-testid="review-effectiveness-window-badge"
        >
          {windowScopeBadge}
        </span>
      }
      flush
    >
      {isLoading ? (
        <div className={styles["noticePad"]}>
          <StateNotice
            kind="loading"
            title="Loading review effectiveness"
            description="Fetching cross-model calibration metrics from /v1/reviews/effectiveness."
          />
        </div>
      ) : activeError !== null && activeResponse === null ? (
        <div className={styles["noticePad"]}>
          <StateNotice
            kind="error"
            title="Unable to load review effectiveness"
            description={activeError}
            onRetry={handleRetry}
          />
        </div>
      ) : (
        <>
          {activeError !== null ? (
            <div className={styles["noticePad"]}>
              <StateNotice
                kind="error"
                title="Review effectiveness refresh failed"
                description={activeError}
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
            <DataTable
              caption={`Peer review effectiveness grouped by author model and reviewer model (${windowScopeBadge})`}
            >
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
                        <DispositionCell
                          label="Fixed"
                          rate={dispositions.fixedRate}
                          count={group.fixed_count}
                          noFindingsToDisposition={
                            dispositions.noFindingsToDisposition
                          }
                        />
                      </td>
                      <td className={dataTableClasses.numeric}>
                        <DispositionCell
                          label="Disputed"
                          rate={dispositions.disputedRate}
                          count={group.disputed_count}
                          noFindingsToDisposition={
                            dispositions.noFindingsToDisposition
                          }
                        />
                      </td>
                      <td className={dataTableClasses.numeric}>
                        <DispositionCell
                          label="Deferred"
                          rate={dispositions.deferredRate}
                          count={group.deferred_count}
                          noFindingsToDisposition={
                            dispositions.noFindingsToDisposition
                          }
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
