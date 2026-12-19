import { useId, useState } from "react";
import type { FormEvent } from "react";
import { useLocation } from "react-router";
import { cx } from "../lib/cx";
import { TIME_WINDOW_PRESETS } from "../lib/filters";
import { routeSupportsAgentFilter } from "../lib/routes";
import { useShell } from "./ShellContext";
import styles from "./FilterToolbar.module.css";

interface CustomEditorDraft {
  readonly from: string;
  readonly to: string;
  readonly error: string | null;
}

export function FilterToolbar() {
  const { pathname } = useLocation();
  const {
    filters,
    getTimeBounds,
    setRepo,
    setAgent,
    setWindowPreset,
    setCustomRange,
    telemetry,
  } = useShell();

  const repoSelectId = useId();
  const agentSelectId = useId();
  const fromInputId = useId();
  const toInputId = useId();

  const windowScopeKey = JSON.stringify([
    filters.window,
    filters.from,
    filters.to,
  ]);
  const [prevWindowScopeKey, setPrevWindowScopeKey] =
    useState<string>(windowScopeKey);
  const [editorDraft, setEditorDraft] = useState<CustomEditorDraft | null>(
    null,
  );

  if (prevWindowScopeKey !== windowScopeKey) {
    setPrevWindowScopeKey(windowScopeKey);
    if (editorDraft !== null) {
      setEditorDraft(null);
    }
  }

  const showAgentFilter = routeSupportsAgentFilter(pathname);
  const isCustomEditorVisible =
    editorDraft !== null || filters.window === "custom";
  const fromDraft = editorDraft?.from ?? filters.from ?? "";
  const toDraft = editorDraft?.to ?? filters.to ?? "";
  const customError = editorDraft?.error ?? null;

  function handleOpenCustom(): void {
    const currentBounds = getTimeBounds();
    setEditorDraft({
      from: filters.from ?? currentBounds.from,
      to: filters.to ?? currentBounds.to,
      error: null,
    });
  }

  function handleSelectPreset(
    preset: Parameters<typeof setWindowPreset>[0],
  ): void {
    setEditorDraft(null);
    setWindowPreset(preset);
  }

  function handleApplyCustom(event: FormEvent<HTMLFormElement>): void {
    event.preventDefault();
    const applied = setCustomRange(fromDraft, toDraft);
    if (!applied) {
      setEditorDraft({
        from: fromDraft,
        to: toDraft,
        error:
          "Enter valid RFC 3339 timestamps (for example 2026-12-12T00:00:00Z) with From <= To.",
      });
      return;
    }
    setEditorDraft({
      from: fromDraft.trim(),
      to: toDraft.trim(),
      error: null,
    });
  }

  return (
    <section className={styles["toolbar"]} aria-label="Scope filters">
      <div className={styles["inner"]}>
        <div className={styles["row"]}>
          <div className={styles["group"]}>
            <div className={styles["pillControl"]}>
              <label htmlFor={repoSelectId} className={styles["pillLabel"]}>
                Repo
              </label>
              <select
                id={repoSelectId}
                aria-label="Repository"
                className={styles["pillSelect"]}
                value={filters.repo ?? ""}
                onChange={(event) => {
                  const next = event.target.value;
                  setRepo(next.length > 0 ? next : null);
                }}
              >
                <option value="">All repositories</option>
                {telemetry.availableRepos.map((repo) => (
                  <option key={repo} value={repo}>
                    {repo}
                  </option>
                ))}
              </select>
            </div>

            {showAgentFilter ? (
              <div className={styles["pillControl"]}>
                <label htmlFor={agentSelectId} className={styles["pillLabel"]}>
                  Agent
                </label>
                <select
                  id={agentSelectId}
                  aria-label="Agent"
                  className={styles["pillSelect"]}
                  value={filters.agent ?? ""}
                  onChange={(event) => {
                    const next = event.target.value;
                    setAgent(next.length > 0 ? next : null);
                  }}
                >
                  <option value="">All agents</option>
                  {telemetry.availableAgents.map((agent) => (
                    <option key={agent} value={agent}>
                      {agent}
                    </option>
                  ))}
                </select>
              </div>
            ) : null}
          </div>

          <div className={styles["group"]}>
            <fieldset
              className={cx(styles["pillControl"], styles["pillFieldset"])}
              aria-label="Time window"
            >
              <span className={styles["pillLabel"]}>Window</span>
              <div className={styles["windowButtons"]}>
                {TIME_WINDOW_PRESETS.map((preset) => {
                  const active =
                    !isCustomEditorVisible && filters.window === preset.value;
                  return (
                    <button
                      key={preset.value}
                      type="button"
                      aria-pressed={active}
                      className={cx(
                        styles["windowButton"],
                        active && styles["windowButtonActive"],
                      )}
                      onClick={() => handleSelectPreset(preset.value)}
                    >
                      {preset.label}
                    </button>
                  );
                })}
                <button
                  type="button"
                  aria-pressed={isCustomEditorVisible}
                  className={cx(
                    styles["windowButton"],
                    isCustomEditorVisible && styles["windowButtonActive"],
                  )}
                  onClick={handleOpenCustom}
                >
                  Custom
                </button>
              </div>
            </fieldset>
          </div>
        </div>

        {isCustomEditorVisible ? (
          <form
            className={styles["customForm"]}
            onSubmit={handleApplyCustom}
            aria-label="Custom RFC 3339 time window"
          >
            <div className={styles["pillControl"]}>
              <label htmlFor={fromInputId} className={styles["pillLabel"]}>
                From
              </label>
              <input
                id={fromInputId}
                type="text"
                className={styles["customInput"]}
                value={fromDraft}
                onChange={(event) =>
                  setEditorDraft({
                    from: event.target.value,
                    to: toDraft,
                    error: customError,
                  })
                }
                placeholder="2026-12-11T00:00:00Z"
                spellCheck={false}
              />
            </div>

            <div className={styles["pillControl"]}>
              <label htmlFor={toInputId} className={styles["pillLabel"]}>
                To
              </label>
              <input
                id={toInputId}
                type="text"
                className={styles["customInput"]}
                value={toDraft}
                onChange={(event) =>
                  setEditorDraft({
                    from: fromDraft,
                    to: event.target.value,
                    error: customError,
                  })
                }
                placeholder="2026-12-12T00:00:00Z"
                spellCheck={false}
              />
            </div>

            <button type="submit" className={styles["applyButton"]}>
              Apply
            </button>

            {customError !== null ? (
              <p className={styles["validationError"]} role="alert">
                {customError}
              </p>
            ) : null}
          </form>
        ) : null}
      </div>
    </section>
  );
}
