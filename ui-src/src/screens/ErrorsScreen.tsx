import { useEffect, useState } from "react";

import { KpiCard } from "../components/KpiCard";
import { ModelList } from "../components/ModelIcon";
import { ModelName } from "../components/ModelName";
import { Panel } from "../components/Panel";
import { Pill } from "../components/Pill";
import { Segmented, type SegmentedOption } from "../components/Segmented";
import { ShareBar } from "../components/ShareBar";
import { api } from "../lib/api";
import { categoryCount, categoryFor, classLabels, reportUrl, warningFilters, type Category, type WarningFilter } from "../lib/errorReport";
import { formatCompact, formatDateTime, formatMs, formatNumber, formatPct } from "../lib/format";
import { useLive } from "../lib/live";
import { navigate, useRoute } from "../lib/router";
import type { ErrorEntry, ErrorGroup, ErrorsRange, ErrorsReport, NameCount, StatsSnapshot, UsageRow } from "../lib/types";
import "../styles/screens/errors.css";

const PAGE_SIZE = 25;
const TOP_REASONS = 5;
const UNRECORDED_REASON = "Reason not recorded (before error capture)";
const DAY_MS = 86_400_000;
const SPARK_DAYS = 7;
const PERCENT = 100;
type ErrorsView = "groups" | "calls";
const VIEWS: readonly SegmentedOption<ErrorsView>[] = [
  { value: "groups", label: "Grouped" },
  { value: "calls", label: "All calls" },
];
const RANGES: readonly SegmentedOption<ErrorsRange>[] = [
  { value: "1d", label: "Today" },
  { value: "7d", label: "7 days" },
  { value: "30d", label: "30 days" },
  { value: "all", label: "All" },
];

interface ReasonGroup {
  readonly reason: string;
  readonly count: number;
  readonly models: readonly string[];
  readonly lastTsMs: number;
}

// A gateway stamps every failure with a unique `request_id=<uuid>`; strip it so repeats group.
const REQUEST_ID = / · request_id=[0-9a-f-]+/i;

function reasonOf(row: UsageRow): string {
  return row.error?.replace(REQUEST_ID, "") ?? UNRECORDED_REASON;
}

function groupReasons(rows: readonly UsageRow[]): readonly ReasonGroup[] {
  const groups = new Map<string, { count: number; models: Set<string>; lastTsMs: number }>();
  for (const row of rows) {
    const reason = reasonOf(row);
    const group = groups.get(reason) ?? { count: 0, models: new Set<string>(), lastTsMs: 0 };
    group.count += 1;
    group.models.add(row.model);
    group.lastTsMs = Math.max(group.lastTsMs, row.ts_ms);
    groups.set(reason, group);
  }
  return [...groups.entries()]
    .map(([reason, group]) => ({ reason, count: group.count, models: [...group.models], lastTsMs: group.lastTsMs }))
    .sort((a, b) => b.count - a.count || b.lastTsMs - a.lastTsMs);
}

function dayOf(tsMs: number): number {
  return Math.floor(tsMs / DAY_MS) * DAY_MS;
}

function lastDays(nowMs: number): number[] {
  const today = dayOf(nowMs);
  return Array.from({ length: SPARK_DAYS }, (_, index) => today - (SPARK_DAYS - 1 - index) * DAY_MS);
}

function dailyErrors(days: readonly number[], rows: readonly UsageRow[]): number[] {
  return days.map((day) => rows.filter((row) => dayOf(row.ts_ms) === day).length);
}

function dailyModels(days: readonly number[], rows: readonly UsageRow[]): number[] {
  return days.map((day) => new Set(rows.filter((row) => dayOf(row.ts_ms) === day).map((row) => row.model)).size);
}

function parseView(value: string | null): ErrorsView {
  return value === "calls" ? "calls" : "groups";
}

function namesLabel(names: readonly NameCount[], total: number): string {
  const shown = names.map((entry) => entry.name).join(", ");
  return total > names.length ? `${shown} +${formatNumber(total - names.length)}` : shown;
}

function parseRange(value: string | null): ErrorsRange {
  if (value === "1d" || value === "7d" || value === "30d" || value === "all") {
    return value;
  }
  return "7d";
}

export function ErrorsScreen() {
  const route = useRoute();
  const range = parseRange(route.query.get("range"));
  const view = parseView(route.query.get("view"));
  const category = categoryFor(route.path, route.query.get("filter"));
  const warnings = category !== "errors" && category !== "recovered";
  const recovered = category === "recovered";
  const title = warnings ? "Warnings" : recovered ? "Recovered" : "Errors";
  const go = (nextRange: ErrorsRange, nextView: ErrorsView, nextCategory: Category = category) =>
    navigate(reportUrl(nextRange, nextView, nextCategory));
  const [loaded, setLoaded] = useState<{ category: Category; report: ErrorsReport } | null>(null);
  const totals = loaded?.report.range === range ? loaded.report : null;
  const report = loaded?.category === category ? totals : null;
  const [loadedAtMs, setLoadedAtMs] = useState(0);
  const [unavailable, setUnavailable] = useState(false);
  const [page, setPage] = useState(0);
  const [reasonFilter, setReasonFilter] = useState<string | null>(null);
  const [showAllReasons, setShowAllReasons] = useState(false);
  const [calls, setCalls] = useState<StatsSnapshot | null>(null);
  const [includeSolved, setShowSolved] = useState(false);
  const showSolved = warnings || recovered || includeSolved;
  const [reloadKey, setReloadKey] = useState(0);
  const [busy, setBusy] = useState(false);
  const [solveError, setSolveError] = useState<string | null>(null);
  const { tick } = useLive();

  useEffect(() => {
    let cancelled = false;
    setUnavailable(false);
    api<ErrorsReport>(`/api/errors?range=${range}&category=${category}`)
      .then((body) => {
        if (!cancelled) {
          setLoaded({ category, report: body });
          setLoadedAtMs(Date.now());
        }
      })
      .catch(() => {
        if (!cancelled) {
          setUnavailable(true);
          setLoaded(null);
        }
      });
    api<StatsSnapshot>(`/api/stats?range=${range}`)
      .then((body) => {
        if (!cancelled) {
          setCalls(body);
        }
      })
      .catch((err: unknown) => {
        if (!cancelled) {
          console.warn("Call totals unavailable for the error rate", err);
          setCalls(null);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [range, category, tick, reloadKey]);

  useEffect(() => {
    setPage(0);
    setReasonFilter(null);
    setSolveError(null);
  }, [range, category]);

  if (unavailable) {
    return (
      <section className="tab active errors">
        <Panel title="Errors unavailable">
          <p className="note" role="status">
            Persistence is off. Set <code>LLM_HUB_PERSISTENT=true</code> to record failed requests.
          </p>
        </Panel>
      </section>
    );
  }

  const allRows: readonly ErrorEntry[] = report?.recent ?? [];
  const solvedCount = totals ? totals.real_errors - totals.open_errors : 0;
  const scopedRows = showSolved ? allRows : allRows.filter((row) => row.resolved_ms === null);
  const reasons = groupReasons(scopedRows);
  const rows = reasonFilter ? scopedRows.filter((row) => reasonOf(row) === reasonFilter) : scopedRows;
  const openInReason = rows.filter((row) => row.resolved_ms === null && row.id !== null);
  const pageCount = Math.max(1, Math.ceil(rows.length / PAGE_SIZE));
  const safePage = Math.min(page, pageCount - 1);
  const pageRows = rows.slice(safePage * PAGE_SIZE, (safePage + 1) * PAGE_SIZE);

  const toggleReason = (reason: string) => {
    setReasonFilter((current) => (current === reason ? null : reason));
    setPage(0);
  };

  const post = (path: string, body: object) => {
    setBusy(true);
    setSolveError(null);
    api<{ updated: number }>(path, { method: "POST", body: JSON.stringify(body) })
      .then(() => setReloadKey((key) => key + 1))
      .catch((err: unknown) => setSolveError(err instanceof Error ? err.message : "Could not update the error"))
      .finally(() => setBusy(false));
  };
  const solve = (ids: readonly number[], solved: boolean) => post("/api/errors/resolve", { ids, solved });
  const solveGroup = (group: ErrorGroup, solved: boolean) =>
    post("/api/errors/resolve-group", { signature: group.signature, class: group.class, range, solved });

  const allGroups: readonly ErrorGroup[] = report?.groups ?? [];
  // The server ranks by total count; with solved hidden, rank by the open count shown.
  const groups = showSolved
    ? allGroups
    : allGroups.filter((group) => group.open > 0).toSorted((a, b) => b.open - a.open || b.last_ts_ms - a.last_ts_ms);
  const groupTotal = groups.reduce((sum, group) => sum + (showSolved ? group.count : group.open), 0);
  // The JSON store keeps no row ids, so it cannot mark errors solved.
  const canSolve = allRows.some((row) => row.id !== null);

  const totalErrors = report ? categoryCount(report, category, showSolved) : 0;
  const empty = !report ? "Loading…" : totalErrors ? "No matching calls in the recent sample." : `No ${recovered ? "recovered calls" : title.toLowerCase()} in this window.`;
  const modelsAffected = new Set(scopedRows.map((row) => row.model)).size;
  const lastError = scopedRows.reduce<UsageRow | null>(
    (latest, row) => (latest === null || row.ts_ms > latest.ts_ms ? row : latest),
    null,
  );
  const rangeLabel = RANGES.find((option) => option.value === range)?.label ?? range;
  const totalCalls = calls?.filterable && calls.range === range ? calls.overview.requests : 0;
  const errorsSub =
    category === "errors" && totalCalls > 0
      ? `${rangeLabel} · ${formatPct((totalErrors / totalCalls) * PERCENT)} of ${formatNumber(totalCalls)} calls`
      : rangeLabel;
  const sparkDays = report && range === "7d" && scopedRows.length === totalErrors ? lastDays(loadedAtMs) : null;
  const shownReasons = showAllReasons ? reasons : reasons.slice(0, TOP_REASONS);
  const reasonsSub =
    reasons.length > TOP_REASONS && !showAllReasons
      ? `Select a reason to show only those calls · top ${TOP_REASONS} of ${formatNumber(reasons.length)}`
      : "Select a reason to show only those calls";

  return (
    <section className={`tab active errors${warnings ? " warning-view" : ""}`} aria-busy={report === null}>
      <div role="tablist" aria-label="Failure reports" className="report-tabs">
        {(["errors", "warnings"] as const).map((tab) => {
          const active = (tab === "warnings") === warnings;
          return <button key={tab} id={`tab-${tab}`} type="button" role="tab" aria-selected={active}
            aria-controls="failure-report" tabIndex={active ? 0 : -1}
            onClick={() => go(range, view, tab)}
            onKeyDown={(event) => {
              if (!["ArrowLeft", "ArrowRight", "Home", "End"].includes(event.key)) return;
              event.preventDefault();
              const next = event.key === "Home" ? "errors" : event.key === "End" ? "warnings" : warnings ? "errors" : "warnings";
              document.getElementById(`tab-${next}`)?.focus();
              if (next !== tab) go(range, view, next);
            }}>
            {tab === "warnings" ? "Warnings" : "Errors"}
            <Pill tone={tab === "warnings" ? "warn" : "danger"}>{totals ? formatNumber(tab === "warnings" ? totals.warning_errors : totals.open_errors) : "…"}</Pill>
          </button>;
        })}
      </div>
      <div role="tabpanel" id="failure-report" aria-labelledby={warnings ? "tab-warnings" : "tab-errors"}>
      <div className="toolbar errors-toolbar">
        <Segmented
          label="Errors period"
          options={RANGES}
          value={range}
          onChange={(value) => go(value, view)}
        />
        <Segmented label="Errors view" options={VIEWS} value={view} onChange={(value) => go(range, value)} />
        {warnings ? <Segmented<WarningFilter> label="Warning type" options={warningFilters} value={category} onChange={(next) => go(range, view, next)} /> : <>
        {!recovered && <button
          type="button"
          className="btn small"
          aria-pressed={showSolved}
          onClick={() => {
            setShowSolved((shown) => !shown);
            setPage(0);
          }}
        >
          {showSolved ? "Hide solved" : `Show solved (${formatNumber(solvedCount)})`}
        </button>}
        <button
          type="button"
          className="btn small"
          aria-pressed={recovered}
          title="Attempts retried on a fallback"
          onClick={() => go(range, view, recovered ? "errors" : "recovered")}
        >
          {recovered ? "Back to errors" : `Recovered (${formatNumber(totals?.recovered_errors ?? 0)})`}
        </button></>}
      </div>

      <p className="dim report-summary" role="status">{totals ? `${formatNumber(totals.total_errors)} failed attempts · ${formatNumber(totals.real_errors)} errors including solved · ${formatNumber(totals.warning_errors)} warnings · ${formatNumber(totals.recovered_errors)} recovered` : "Loading report…"}</p>
      <div className="errors-kpis">
        <KpiCard
          label={title}
          value={report ? formatNumber(totalErrors) : "…"}
          sub={errorsSub}
          tone={totalErrors > 0 ? warnings ? "warn" : recovered ? "info" : "danger" : "default"}
          series={sparkDays ? dailyErrors(sparkDays, scopedRows) : undefined}
          seriesLabel={`${title} per day, last 7 days`}
        />
        <KpiCard
          label="Distinct reasons"
          value={report ? formatNumber(view === "groups" ? groups.length : reasons.length) : "…"}
          sub={view === "groups" ? "In displayed groups" : "In recent calls"}
        />
        <KpiCard
          label="Models affected"
          value={report ? formatNumber(modelsAffected) : "…"}
          sub="In recent failures"
          series={sparkDays ? dailyModels(sparkDays, scopedRows) : undefined}
          seriesLabel="Models with a failure per day, last 7 days"
        />
        <KpiCard
          label="Last occurrence"
          value={!report ? "…" : lastError ? formatDateTime(lastError.ts_ms) : "None"}
          sub={lastError ? `Most recent call · ${lastError.model}` : "In recent calls"}
        />
      </div>

      {view === "groups" ? (
        <div className="stack errors-body">
          {solveError ? (
            <p className="note" role="alert">
              {solveError}
            </p>
          ) : null}
          <Panel
            title={warnings ? "Warning groups" : recovered ? "Recovered groups" : "Error groups"}
            sub={`Grouped by reason · ${formatNumber(groupTotal)} of ${formatNumber(totalErrors)} attempts shown`}
          >
            <div className="table-scroll">
              <table className="table errors-reasons errors-groups">
                <thead>
                  <tr>
                    <th className="num">Count</th>
                    <th>Share</th>
                    <th>Signature</th>
                    {warnings && <th>Provider</th>}
                    <th>Models</th>
                    <th>Last seen</th>
                    {warnings ? <th>Reset</th> : <th>
                      <span className="sr-only">Action</span>
                    </th>}
                  </tr>
                </thead>
                <tbody>
                  {groups.length === 0 ? (
                    <tr>
                      <td colSpan={warnings ? 7 : 6} className="dim errors-empty" role="status">
                        {empty}
                      </td>
                    </tr>
                  ) : (
                    groups.map((group) => {
                      const shown = showSolved ? group.count : group.open;
                      const share = groupTotal > 0 ? shown / groupTotal : 0;
                      return (
                        <tr key={`${group.class}:${group.signature}`}>
                          <td
                            className="num errors-reason-count"
                            title={`${formatNumber(group.open)} open, ${formatNumber(group.resolved)} solved`}
                          >
                            {formatCompact(shown)}×
                          </td>
                          <td>
                            <ShareBar fraction={share} label={`${formatPct(share * PERCENT)} of failures`} />
                          </td>
                          <td className="mono errors-reason-text" title={group.sample ?? group.signature}>
                            {warnings && <Pill tone="warn">{classLabels[group.class]}</Pill>} {group.signature}
                          </td>
                          {warnings && <td data-label="Provider">{namesLabel(group.profiles, group.profile_count)}</td>}
                          <td
                            className="mono errors-reason-models"
                            data-label="Models"
                            title={`Profiles: ${namesLabel(group.profiles, group.profile_count)}`}
                          >
                            <ModelList ids={group.models.map((entry) => entry.name)} />
                            {group.model_count > group.models.length ? ` +${formatNumber(group.model_count - group.models.length)}` : null}
                          </td>
                          <td className="nowrap errors-reason-last" data-label="Last seen">{formatDateTime(group.last_ts_ms)}</td>
                          <td className="nowrap" data-label="Reset">
                            {warnings ? group.reset_ms ? formatDateTime(group.reset_ms) : "Unknown" : !canSolve ? (
                              <span className="dim" title="Solved state needs the SQLite store">
                                n/a
                              </span>
                            ) : group.open > 0 ? (
                              <button
                                type="button"
                                className="btn small"
                                disabled={busy}
                                onClick={() => solveGroup(group, true)}
                              >
                                Resolve group
                              </button>
                            ) : (
                              <button
                                type="button"
                                className="btn small"
                                disabled={busy}
                                onClick={() => solveGroup(group, false)}
                              >
                                Reopen group
                              </button>
                            )}
                          </td>
                        </tr>
                      );
                    })
                  )}
                </tbody>
              </table>
            </div>
          </Panel>
        </div>
      ) : (
        <div className="stack errors-body">
          {reasons.length > 0 ? (
            <Panel
              title="Top reasons"
              sub={reasonsSub}
              actions={
                <>
                  {!warnings && reasonFilter && openInReason.length > 0 ? (
                    <button
                      type="button"
                      className="btn small"
                      disabled={busy}
                      onClick={() => solve(openInReason.map((row) => row.id as number), true)}
                    >
                      Mark {formatNumber(openInReason.length)} solved
                    </button>
                  ) : null}
                  {reasonFilter ? (
                    <button
                      type="button"
                      className="chip errors-filter-chip"
                      title="Clear the reason filter"
                      onClick={() => toggleReason(reasonFilter)}
                    >
                      Filter: <span className="errors-filter-text">{reasonFilter}</span>
                      <span aria-hidden="true">×</span>
                    </button>
                  ) : null}
                  {reasons.length > TOP_REASONS ? (
                    <button type="button" className="btn small" onClick={() => setShowAllReasons((shown) => !shown)}>
                      {showAllReasons ? `Show top ${TOP_REASONS}` : "Show all reasons"}
                    </button>
                  ) : null}
                </>
              }
            >
              <div className="table-scroll">
                <table className="table errors-reasons">
                  <thead>
                    <tr>
                      <th className="num">Count</th>
                      <th>Share</th>
                      <th>Reason</th>
                      <th>Models</th>
                      <th>Last</th>
                      <th>
                        <span className="sr-only">Filter</span>
                      </th>
                    </tr>
                  </thead>
                  <tbody>
                    {shownReasons.map((group) => {
                      const active = reasonFilter === group.reason;
                      const share = scopedRows.length > 0 ? group.count / scopedRows.length : 0;
                      return (
                        <tr key={group.reason} className={active ? "errors-reason-active" : undefined}>
                          <td className="num errors-reason-count">{formatNumber(group.count)}×</td>
                          <td>
                            <ShareBar fraction={share} label={`${formatPct(share * PERCENT)} of failures`} />
                          </td>
                          <td className="mono errors-reason-text" title={group.reason}>
                            {group.reason}
                          </td>
                          <td className="mono errors-reason-models"><ModelList ids={group.models} /></td>
                          <td className="nowrap errors-reason-last">{formatDateTime(group.lastTsMs)}</td>
                          <td>
                            <button
                              type="button"
                              className={active ? "chip active" : "chip"}
                              aria-pressed={active}
                              aria-label={active ? `Stop filtering by ${group.reason}` : `Filter by ${group.reason}`}
                              onClick={() => toggleReason(group.reason)}
                            >
                              {active ? "On" : "Filter"}
                            </button>
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            </Panel>
          ) : null}

          {solveError ? (
            <p className="note" role="alert">
              {solveError}
            </p>
          ) : null}

          <Panel
            title={warnings ? "Warning calls" : recovered ? "Recovered calls" : "Failed calls"}
            sub={`${formatNumber(rows.length)} shown${reasonFilter ? ", filtered by reason" : ""}`}
            actions={
              <div className="usage-pager">
                <button
                  type="button"
                  className="btn small usage-page-btn"
                  disabled={safePage <= 0}
                  onClick={() => setPage(safePage - 1)}
                >
                  Prev
                </button>
                <span className="dim">
                  Page {safePage + 1} of {pageCount}
                </span>
                <button
                  type="button"
                  className="btn small usage-page-btn"
                  disabled={safePage >= pageCount - 1}
                  onClick={() => setPage(safePage + 1)}
                >
                  Next
                </button>
              </div>
            }
          >
            <div className="table-scroll errors-table-scroll">
              <table className="table errors-table">
                <thead>
                  <tr>
                    <th>Time</th>
                    {warnings && <th>Provider</th>}
                    <th>Model</th>
                    <th className="num">Status</th>
                    <th className="num">Latency</th>
                    <th>Reason</th>
                    <th>{warnings ? "Reset" : "Solved"}</th>
                  </tr>
                </thead>
                <tbody>
                  {pageRows.length === 0 ? (
                    <tr>
                      <td colSpan={warnings ? 7 : 6} className="dim errors-empty" role="status">
                        {empty}
                      </td>
                    </tr>
                  ) : (
                    pageRows.map((row) => (
                      <tr key={`${row.ts_ms}-${row.model}-${row.status}-${row.latency_ms}`}>
                        <td className="mono nowrap" data-label="Time">{formatDateTime(row.ts_ms)}</td>
                        {warnings && <td data-label="Provider">{row.served_provider ?? row.profile}</td>}
                        <td className="mono nowrap" data-label="Model"><ModelName id={row.model} profile={row.profile} /></td>
                        <td data-label="Status" className={warnings || recovered ? "num" : "num t-err"}>{row.status}</td>
                        <td className="num nowrap" data-label="Latency">{formatMs(row.latency_ms)}</td>
                        <td className="mono errors-call-reason" title={row.error ?? undefined}>
                          {warnings && <Pill tone="warn">{classLabels[row.class]}</Pill>} {row.error ?? <span className="dim">not recorded</span>}
                        </td>
                        <td className="nowrap" data-label="Reset">
                          {warnings ? row.reset_ms ? formatDateTime(row.reset_ms) : "Unknown" : row.id === null ? (
                            <span className="dim" title="Solved state needs the SQLite store">
                              n/a
                            </span>
                          ) : row.resolved_ms !== null ? (
                            <button type="button" className="btn small" disabled={busy} onClick={() => solve([row.id as number], false)}>
                              Reopen
                            </button>
                          ) : (
                            <button type="button" className="btn small" disabled={busy} onClick={() => solve([row.id as number], true)}>
                              Mark solved
                            </button>
                          )}
                        </td>
                      </tr>
                    ))
                  )}
                </tbody>
              </table>
            </div>
          </Panel>
        </div>
      )}
      </div>
    </section>
  );
}
