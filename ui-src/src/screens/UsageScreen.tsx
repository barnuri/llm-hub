import { useEffect, useMemo, useState } from "react";

import { DataTable } from "../components/DataTable";
import { Heat } from "../components/Heat";
import { LiveFeed } from "../components/LiveFeed";
import { LiveIndicator } from "../components/LiveIndicator";
import { KpiCard, type KpiTone } from "../components/KpiCard";
import { ModelName } from "../components/ModelName";
import { ModelTag } from "../components/ModelTag";
import { Panel } from "../components/Panel";
import { Pill } from "../components/Pill";
import { Segmented, type SegmentedOption } from "../components/Segmented";
import { UpstreamBarsChart } from "../components/UpstreamBarsChart";
import {
  UsageChartLegend,
  UsageTrendChart,
  defaultHidden,
  rankModels,
  shortModel,
} from "../components/UsageModelChart";
import { api } from "../lib/api";
import { statusTone } from "../lib/errorReport";
import { latencyHeat, ttftHeat } from "../lib/colors";
import { formatDate, formatDateTime, formatHourMinute, formatMs, formatNumber, formatPct, formatUsd } from "../lib/format";
import { useFreshKeys, useLive } from "../lib/live";
import { navigate, setQueryParam } from "../lib/router";
import { formatBucket, type SeriesBucket, stackByUpstream, type UpstreamStacks } from "../lib/series";
import type {
  CacheStats,
  CopilotQuota,
  CopilotUsageReport,
  ErrorsReport,
  QuotaDailyDelta,
  QuotaHistory,
  SeriesPoint,
  StatsEntry,
  StatsSnapshot,
  UsageReport,
  UsageRow,
  UsageSourcesReport,
} from "../lib/types";
import "../styles/screens/overview.css";

const PAGE_SIZE = 25;
const SPARK_DAYS = 7;
const DAY_MS = 86_400_000;
const TOP_MODELS = 8;
const PREMIUM_QUOTA_ID = "premium_interactions";
const QUOTA_WARN_PCT = 20;
const QUOTA_DANGER_PCT = 5;
const KPI_COUNT = 6;

export type OverviewPeriod = "1d" | "7d" | "30d" | "all";

type ChartView = "upstreams" | "models";

const PERIOD_OPTIONS: readonly SegmentedOption<OverviewPeriod>[] = [
  { value: "1d", label: "24 h" },
  { value: "7d", label: "7 d" },
  { value: "30d", label: "30 d" },
  { value: "all", label: "All" },
];

const PERIOD_LABELS: Readonly<Record<OverviewPeriod, string>> = {
  "1d": "last 24 hours",
  "7d": "last 7 days",
  "30d": "last 30 days",
  all: "all time",
};

/** The periods the screen does not load on every refresh. */
type LongPeriod = Extract<OverviewPeriod, "30d" | "all">;

interface LongWindow {
  readonly period: LongPeriod;
  readonly snapshot: StatsSnapshot;
  readonly openErrors: number | null;
}

const VIEW_OPTIONS: readonly SegmentedOption<ChartView>[] = [
  { value: "upstreams", label: "Upstreams" },
  { value: "models", label: "Models" },
];

interface DailyTotals {
  readonly days: number[];
  readonly requests: number[];
  readonly tokensIn: number[];
  readonly tokensOut: number[];
  readonly cost: number[];
  readonly cacheHit: number[];
}

export function cacheHitTone(hitRatePct: number): KpiTone {
  if (hitRatePct < 60) return "danger";
  if (hitRatePct < 80) return "warn";
  return "default";
}

function periodUsable(snapshot: StatsSnapshot | null, range: string): snapshot is StatsSnapshot {
  return snapshot !== null && snapshot.filterable && snapshot.range === range;
}

function dailyTotals(series: readonly SeriesPoint[], maxDays = SPARK_DAYS): DailyTotals {
  const byDay = new Map<number, { requests: number; tokensIn: number; tokensOut: number; cost: number; cacheRead: number }>();
  for (const point of series) {
    const day = byDay.get(point.ts_ms) ?? { requests: 0, tokensIn: 0, tokensOut: 0, cost: 0, cacheRead: 0 };
    day.requests += point.requests;
    day.tokensIn += point.tokens_in;
    day.tokensOut += point.tokens_out;
    day.cost += point.cost_usd;
    day.cacheRead += point.cache_read_tokens;
    byDay.set(point.ts_ms, day);
  }
  const days = [...byDay.entries()].sort(([left], [right]) => left - right).slice(-maxDays);
  return {
    days: days.map(([ts]) => ts),
    requests: days.map(([, totals]) => totals.requests),
    tokensIn: days.map(([, totals]) => totals.tokensIn),
    tokensOut: days.map(([, totals]) => totals.tokensOut),
    cost: days.map(([, totals]) => totals.cost),
    cacheHit: days.map(([, totals]) => totals.tokensIn > 0 ? (totals.cacheRead / totals.tokensIn) * 100 : 0),
  };
}

/** Errors per series day; the errors endpoint returns at most its recent-row limit, so busy weeks undercount. */
function dailyErrors(days: readonly number[], rows: readonly UsageRow[]): number[] {
  return days.map((day) => rows.filter((row) => Math.floor(row.ts_ms / DAY_MS) * DAY_MS === day).length);
}

function sum(values: readonly number[]): number {
  return values.reduce((total, value) => total + value, 0);
}

function pickQuota(report: CopilotUsageReport | null): CopilotQuota | null {
  const quotas = report?.quotas ?? [];
  return quotas.find((quota) => quota.id === PREMIUM_QUOTA_ID) ?? quotas[0] ?? null;
}

/** The burn rows of the quota the card shows, for the profile that reported it. */
function dailyBurn(
  history: QuotaHistory | null,
  report: CopilotUsageReport | null,
  quota: CopilotQuota | null,
): readonly QuotaDailyDelta[] {
  if (!history || !report || !quota) {
    return [];
  }
  return history.daily.filter((row) => row.profile === report.profile && row.quota === quota.id);
}

function quotaTone(quota: CopilotQuota): KpiTone {
  if (quota.remainingPercentage <= QUOTA_DANGER_PCT) {
    return "danger";
  }
  if (quota.remainingPercentage <= QUOTA_WARN_PCT) {
    return "warn";
  }
  return "default";
}

function quotaUnit(quota: CopilotQuota): string {
  switch (quota.unit) {
    case "aic":
      return "AIC";
    case "usd":
      return "USD";
    case "tokens":
      return "tokens";
    default:
      return "requests";
  }
}

/** A quota amount in its own unit: dollars for a budget, a plain count otherwise. */
function quotaAmount(quota: CopilotQuota, value: number): string {
  return quota.unit === "usd" ? formatUsd(value) : formatNumber(value);
}

const QUOTA_WORDS: Readonly<Record<string, string>> = {
  budget: "Budget",
  requests: "Requests",
  tokens: "Tokens",
};

/** `openai:budget:1M` reads as `openai · Budget · 1M`. */
function quotaLabel(id: string): string {
  return id
    .split(":")
    .map((part) => QUOTA_WORDS[part] ?? part)
    .join(" · ");
}

function quotaUsedPct(quota: CopilotQuota): number {
  return Math.min(100, Math.max(0, 100 - quota.remainingPercentage));
}

function quotaReset(quota: CopilotQuota): string | null {
  const resetMs = quota.resetDate ? Date.parse(quota.resetDate) : Number.NaN;
  return Number.isFinite(resetMs) ? formatDate(resetMs) : null;
}

function formatClock(date: Date): string {
  return formatHourMinute(date.getTime());
}

function hoverReadout(stacks: UpstreamStacks, index: number | null, bucket: SeriesBucket): string | null {
  const entry = index === null ? undefined : stacks.buckets[index];
  if (!entry) {
    return null;
  }
  const parts = stacks.groups.map(
    (group, groupIndex) => `${group.label} ${formatNumber(entry.values[groupIndex] ?? 0)}`,
  );
  return [formatBucket(entry.ts, bucket), `${formatNumber(entry.total)} req`, ...parts].join(" · ");
}

interface QuotaPanelProps {
  readonly quota: CopilotQuota | null;
  readonly burn: readonly QuotaDailyDelta[];
}

function QuotaBurnTable({ rows, unit }: { readonly rows: readonly QuotaDailyDelta[]; readonly unit: string }) {
  return (
    <DataTable
      wrapClassName="quota-burn"
      columns={[{ label: "Day" }, { label: `Used (${unit})`, numeric: true }, { label: "USD", numeric: true }]}
      rows={rows.map((row) => ({
        key: row.day,
        cells: [
          { content: row.day, className: "mono" },
          { content: formatNumber(row.used_delta) },
          { content: row.used_usd_delta === null ? "—" : formatUsd(row.used_usd_delta) },
        ],
      }))}
      empty="No daily burn yet. The hub reads the quota every 15 minutes."
      emptyClassName="note quota-burn-note"
    />
  );
}

function QuotaPanel({ quota, burn }: QuotaPanelProps) {
  if (!quota) {
    return (
      <Panel title="Copilot quota">
        <p className="note">No Copilot quota available. Add a GitHub Copilot profile to track it.</p>
      </Panel>
    );
  }
  const used = quotaUsedPct(quota);
  const tone = quotaTone(quota);
  const reset = quotaReset(quota);
  return (
    <Panel title="Copilot quota" sub={quota.unit === "aic" ? "AI credits" : "Premium requests"} className="quota">
      <div className="quota-value">
        <span className="quota-pct">{formatPct(used)}</span>
        <span className="dim">used</span>
      </div>
      <div
        className={tone === "default" ? "quota-bar" : `quota-bar tone-${tone}`}
        role="meter"
        aria-label="Copilot quota used"
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={Math.round(used)}
      >
        <span className="quota-fill" style={{ width: `${used}%` }} />
      </div>
      <div className="quota-meta">
        <span className="mono">
          {formatNumber(quota.used)} / {formatNumber(quota.entitlement)} {quotaUnit(quota)}
        </span>
        {reset ? <span className="dim">Resets {reset}</span> : null}
      </div>
      <QuotaBurnTable rows={burn} unit={quotaUnit(quota)} />
    </Panel>
  );
}

interface GatewayQuota {
  readonly label: string;
  readonly report: CopilotUsageReport;
}

/** The quota of every non-Copilot profile that has a usage source. A failed profile is left out. */
async function loadGatewayQuotas(): Promise<readonly GatewayQuota[]> {
  const { sources } = await api<UsageSourcesReport>("/api/usage/sources");
  const results = await Promise.allSettled(
    sources
      .filter((source) => source.kind !== "copilot")
      .map(async (source) => ({
        label: source.label,
        report: await api<CopilotUsageReport>(`/api/profiles/${encodeURIComponent(source.profile)}/usage`),
      })),
  );
  return results.flatMap((result) => (result.status === "fulfilled" ? [result.value] : []));
}

function QuotaRow({ quota }: { readonly quota: CopilotQuota }) {
  const used = quotaUsedPct(quota);
  const tone = quotaTone(quota);
  const reset = quotaReset(quota);
  const suffix = quota.unit === "usd" ? "" : ` ${quotaUnit(quota)}`;
  return (
    <div className="quota-row">
      <div className="quota-row-head">
        <span>{quotaLabel(quota.id)}</span>
        <span className="mono">{formatPct(used)}</span>
      </div>
      <div
        className={tone === "default" ? "quota-bar" : `quota-bar tone-${tone}`}
        role="meter"
        aria-label={`${quotaLabel(quota.id)} used`}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={Math.round(used)}
      >
        <span className="quota-fill" style={{ width: `${used}%` }} />
      </div>
      <div className="quota-meta">
        <span className="mono">
          {quotaAmount(quota, quota.used)} / {quotaAmount(quota, quota.entitlement)}
          {suffix}
        </span>
        {reset ? <span className="dim">Resets {reset}</span> : null}
      </div>
    </div>
  );
}

function GatewayQuotaPanel({ label, report }: GatewayQuota) {
  return (
    <Panel title={`${label} quota`} sub={report.kind === "bifrost" ? "Bifrost virtual key" : report.kind} className="quota">
      {report.quotas.map((quota) => (
        <QuotaRow key={quota.id} quota={quota} />
      ))}
    </Panel>
  );
}

interface TopModelsProps {
  readonly models: readonly StatsEntry[];
  readonly totalRequests: number;
}

function TopModels({ models, totalRequests }: TopModelsProps) {
  const top = [...models]
    .filter((entry) => entry.requests > 0)
    .sort((left, right) => right.requests - left.requests)
    .slice(0, TOP_MODELS);

  return (
    <Panel title="Top models" sub="By requests" className="top-models">
      {top.length === 0 ? (
        <p className="note">No model traffic in this window.</p>
      ) : (
        <div className="table-scroll">
          <table className="table">
            <thead>
              <tr>
                <th>Model</th>
                <th className="num">Requests</th>
                <th>Share</th>
              </tr>
            </thead>
            <tbody>
              {top.map((entry) => {
                const share = totalRequests > 0 ? (entry.requests / totalRequests) * 100 : 0;
                return (
                  <tr key={entry.key}>
                    <td className="mono" title={`${entry.key} · ${formatUsd(entry.cost_usd)}`}>
                      <ModelName id={entry.key} />
                    </td>
                    <td className="num">{formatNumber(entry.requests)}</td>
                    <td>
                      <span className="share">
                        <span className="share-bar" aria-hidden="true">
                          <span className="share-fill" style={{ width: `${share}%` }} />
                        </span>
                        <span className="share-value">{formatPct(share)}</span>
                      </span>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}
    </Panel>
  );
}

interface UsageScreenProps {
  readonly period: OverviewPeriod;
}

function rowKey(row: UsageRow): string {
  return `${row.ts_ms}-${row.model}-${row.status}-${row.latency_ms}`;
}

export function UsageScreen({ period }: UsageScreenProps) {
  const [today, setToday] = useState<StatsSnapshot | null>(null);
  const [week, setWeek] = useState<StatsSnapshot | null>(null);
  const [longWindow, setLongWindow] = useState<LongWindow | null>(null);
  const [report, setReport] = useState<UsageReport | null>(null);
  const [copilot, setCopilot] = useState<CopilotUsageReport | null>(null);
  const [gateways, setGateways] = useState<readonly GatewayQuota[]>([]);
  const [quotaHistory, setQuotaHistory] = useState<QuotaHistory | null>(null);
  const [openErrors, setOpenErrors] = useState<{ today: number; week: number } | null>(null);
  const [weekErrors, setWeekErrors] = useState<readonly UsageRow[] | null>(null);
  const [cacheToday, setCacheToday] = useState<CacheStats | null>(null);
  const [loadedAt, setLoadedAt] = useState<Date | null>(null);
  const [historyOff, setHistoryOff] = useState(false);
  const [loading, setLoading] = useState(true);
  const [page, setPage] = useState(0);
  const [hidden, setHidden] = useState<Set<string>>(() => new Set());
  const [legendReady, setLegendReady] = useState(false);
  const [showRequests, setShowRequests] = useState(true);
  const [showCost, setShowCost] = useState(true);
  const [view, setView] = useState<ChartView>("upstreams");
  const [hoveredBar, setHoveredBar] = useState<number | null>(null);
  const { tick } = useLive();

  useEffect(() => {
    let cancelled = false;

    const load = async () => {
      const [todayResult, weekResult, usageResult, copilotResult, errorsResult, errorsTodayResult, quotaResult, gatewayResult, cacheTodayResult] =
        await Promise.allSettled([
          api<StatsSnapshot>("/api/stats?range=1d"),
          api<StatsSnapshot>("/api/stats?range=7d"),
          api<UsageReport>("/api/usage"),
          api<CopilotUsageReport>("/api/copilot/usage"),
          api<ErrorsReport>("/api/errors?range=7d"),
          api<ErrorsReport>("/api/errors?range=1d"),
          api<QuotaHistory>("/api/copilot/usage/history?range=7d"),
          loadGatewayQuotas(),
          api<CacheStats>("/api/cache?range=1d"),
        ]);
      if (cancelled) {
        return;
      }
      if (todayResult.status === "fulfilled") {
        setToday(todayResult.value);
      }
      if (weekResult.status === "fulfilled") {
        setWeek(weekResult.value);
      }
      if (usageResult.status === "fulfilled") {
        setReport(usageResult.value);
      } else {
        setHistoryOff(true);
      }
      if (copilotResult.status === "fulfilled") {
        setCopilot(copilotResult.value);
      }
      if (errorsResult.status === "fulfilled") {
        const open = errorsResult.value.recent.filter((row) => row.class === "real" && row.resolved_ms === null);
        setWeekErrors(open.length === errorsResult.value.open_errors ? open : null);
        if (errorsTodayResult.status === "fulfilled") {
          setOpenErrors({ today: errorsTodayResult.value.open_errors, week: errorsResult.value.open_errors });
        }
      }
      if (quotaResult.status === "fulfilled") {
        setQuotaHistory(quotaResult.value);
      }
      if (gatewayResult.status === "fulfilled") {
        setGateways(gatewayResult.value);
      }
      if (cacheTodayResult.status === "fulfilled") {
        setCacheToday(cacheTodayResult.value);
      }
      setLoadedAt(new Date());
      setLoading(false);
    };

    void load();
    return () => {
      cancelled = true;
    };
  }, [tick]);

  useEffect(() => {
    if (period !== "30d" && period !== "all") {
      return;
    }
    let cancelled = false;
    void Promise.allSettled([
      api<StatsSnapshot>(`/api/stats?range=${period}`),
      api<ErrorsReport>(`/api/errors?range=${period}`),
    ]).then(([stats, errors]) => {
      if (!cancelled && stats.status === "fulfilled") {
        const openCount = errors.status === "fulfilled" ? errors.value.open_errors : null;
        setLongWindow({ period, snapshot: stats.value, openErrors: openCount });
      }
    });
    return () => {
      cancelled = true;
    };
  }, [period, tick]);

  const weekReady = periodUsable(week, "7d");
  const todayReady = periodUsable(today, "1d");
  const longModels = longWindow?.period === period ? longWindow.snapshot.models : [];
  const longRange = period === "30d" || period === "all";
  const ranked = rankModels(longRange ? longModels : weekReady ? week.models : (today?.models ?? []));

  // A long period ranks other models, so the default legend applies again.
  useEffect(() => {
    setLegendReady(false);
  }, [longRange ? period : "short"]);

  useEffect(() => {
    if (legendReady || ranked.length === 0) {
      return;
    }
    if (!longRange && !todayReady && !weekReady) {
      return;
    }
    setHidden(defaultHidden(ranked));
    setLegendReady(true);
  }, [legendReady, longRange, ranked, todayReady, weekReady]);

  const isWeek = period === "7d";
  const isLong = period === "30d" || period === "all";
  const bucket: SeriesBucket = period === "1d" ? "hour" : "day";
  const long = longWindow?.period === period ? longWindow : null;
  const selected = isLong ? (long?.snapshot ?? null) : isWeek ? week : today;
  const snapshot = periodUsable(selected, period) ? selected : null;
  const series = snapshot?.series;
  const stacks = useMemo(() => stackByUpstream(series ?? []), [series]);

  const rows = report?.recent ?? [];
  const freshKeys = useFreshKeys(rows.map(rowKey));
  const pageCount = Math.max(1, Math.ceil(rows.length / PAGE_SIZE));
  const safePage = Math.min(page, pageCount - 1);
  const pageRows = rows.slice(safePage * PAGE_SIZE, (safePage + 1) * PAGE_SIZE);

  const toggleModel = (key: string) => {
    setHidden((current) => {
      const next = new Set(current);
      if (next.has(key)) {
        next.delete(key);
        return next;
      }
      const visible = ranked.filter((model) => !next.has(model)).length;
      if (visible <= 1) {
        return current;
      }
      next.add(key);
      return next;
    });
  };

  const changePeriod = (value: OverviewPeriod) => {
    setHoveredBar(null);
    setQueryParam("range", value);
  };

  const daily = isLong
    ? dailyTotals(series ?? [], Number.MAX_SAFE_INTEGER)
    : dailyTotals(weekReady ? (week.series ?? []) : []);
  // A sparkline holds a week of bars, so long periods show none.
  const spark = (values: number[]): number[] | undefined => (isLong ? undefined : values);
  const periodOpenErrors = isLong ? long?.openErrors : openErrors ? (isWeek ? openErrors.week : openErrors.today) : null;
  const weekCacheRead = (week?.series ?? []).reduce((sum, point) => sum + point.cache_read_tokens, 0);
  const weekCacheInput = (week?.series ?? []).reduce((sum, point) => sum + point.tokens_in, 0);
  const weekCacheHitPct = weekCacheInput > 0 ? (weekCacheRead / weekCacheInput) * 100 : 0;
  const errorSeries = weekErrors ? dailyErrors(daily.days, weekErrors) : [];
  const weekSub = (values: readonly number[], format: (value: number) => string): string | undefined => {
    if (values.length === 0) {
      return undefined;
    }
    return period === "1d" ? `${format(sum(values))} in 7 days` : `${format(sum(values) / values.length)} per day avg`;
  };
  const quota = pickQuota(copilot);
  const requestsOn = showRequests || !showCost;
  const costOn = showCost || !showRequests;
  const windowLabel = PERIOD_LABELS[period];
  const readout = view === "upstreams" ? hoverReadout(stacks, hoveredBar, bucket) : null;

  const pageHead = (
    <div className="page-head">
      <h1 className="page-title">Overview</h1>
      <span className="page-sub mono">
        {period === "1d" ? "today" : windowLabel}
        {loadedAt ? ` · updated ${formatClock(loadedAt)}` : ""}
      </span>
      <span className="page-live">
        <LiveIndicator updatedAt={loadedAt ? loadedAt.getTime() : null} />
      </span>
    </div>
  );

  if (loading) {
    return (
      <section className="tab active overview" aria-busy="true" aria-live="polite">
        {pageHead}
        <div className="kpi-strip">
          {Array.from({ length: KPI_COUNT }, (_, index) => (
            <div key={index} className="skeleton kpi-skeleton" />
          ))}
        </div>
        <div className="skeleton overview-skeleton-chart" />
      </section>
    );
  }

  return (
    <section className="tab active overview">
      {pageHead}
      {snapshot ? (
        <>
        <div className="kpi-strip">
          <KpiCard
            label="Requests"
            value={formatNumber(snapshot.overview.requests)}
            sub={weekSub(daily.requests, formatNumber)}
            series={spark(daily.requests)}
          />
          <KpiCard
            label="Errors"
            value={formatNumber(periodOpenErrors ?? snapshot.overview.errors)}
            sub={
              snapshot.overview.requests > 0
                ? `${formatPct((snapshot.overview.errors / snapshot.overview.requests) * 100)} of requests failed (incl. solved)`
                : "No requests yet"
            }
            series={spark(errorSeries)}
            tone="danger"
            onClick={() => navigate(`/errors?range=${period}`)}
          />
          <KpiCard
            label="Tokens in"
            value={formatNumber(snapshot.overview.tokens_in)}
            sub={weekSub(daily.tokensIn, formatNumber)}
            series={spark(daily.tokensIn)}
            tone="info"
          />
          <KpiCard
            label="Tokens out"
            value={formatNumber(snapshot.overview.tokens_out)}
            sub={weekSub(daily.tokensOut, formatNumber)}
            series={spark(daily.tokensOut)}
            tone="violet"
          />
          <KpiCard
            label="Cost"
            value={formatUsd(snapshot.overview.cost_usd)}
            sub={weekSub(daily.cost, formatUsd)}
            series={spark(daily.cost)}
            tone="cyan"
          />
          {quota ? (
            <KpiCard
              label="Copilot quota"
              value={formatPct(quotaUsedPct(quota))}
              sub={`${formatNumber(quota.used)} / ${formatNumber(quota.entitlement)} ${quotaUnit(quota)}`}
              tone={quotaTone(quota)}
            />
          ) : (
            <KpiCard label="Copilot quota" value="—" sub="Not connected" />
          )}
        </div>
        <div className="kpi-strip">
          <KpiCard
            label="Cache hit"
            value={formatPct(snapshot.overview.cache_hit_rate_pct)}
            sub={`${formatNumber(cacheToday?.big_misses ?? 0)} big misses today${isLong ? "" : ` · ${formatPct(weekCacheHitPct)} in 7 days`}`}
            series={spark(daily.cacheHit)}
            seriesLabel="Cache hit rate, last 7 days"
            tone={cacheHitTone(snapshot.overview.cache_hit_rate_pct)}
          />
          <KpiCard
            label="Keep-warm pings"
            value={formatNumber(snapshot.overview.keepwarm_pings)}
            sub={`${formatUsd(snapshot.overview.keepwarm_cost_usd)} ping cost${snapshot.overview.persisted ? "" : " · not persisted"}`}
            onClick={() => navigate("/overview/keep-warm")}
          />
          <KpiCard
            label="Write saved (est.)"
            value={formatUsd(snapshot.overview.est_write_saved_usd)}
            sub={`${formatNumber(snapshot.overview.idle_returns_cached)} returns read the cache`}
          />
        </div>
        </>
      ) : (
        <p className="note" role="status">
          {isLong && !long ? "Loading this window…" : "Day filters need persistence — totals for this window are not available."}
        </p>
      )}

      {snapshot ? (
        <div className="overview-grid">
          <Panel
            title={view === "upstreams" ? `Requests by upstream · ${windowLabel}` : `Model usage · ${windowLabel}`}
            sub={readout ?? undefined}
            className="overview-chart"
            actions={
              <>
                <Segmented label="Chart" options={VIEW_OPTIONS} value={view} onChange={setView} />
                <Segmented label="Period" options={PERIOD_OPTIONS} value={period} onChange={changePeriod} />
              </>
            }
          >
            {view === "upstreams" ? (
              <UpstreamBarsChart stacks={stacks} bucket={bucket} hovered={hoveredBar} onHover={setHoveredBar} />
            ) : (
              <>
                <UsageChartLegend
                  ranked={ranked}
                  hidden={hidden}
                  onToggle={toggleModel}
                  showRequests={requestsOn}
                  showCost={costOn}
                  onToggleRequests={() => setShowRequests((current) => !current)}
                  onToggleCost={() => setShowCost((current) => !current)}
                />
                <UsageTrendChart
                  key={period}
                  title={period === "1d" ? "Today" : windowLabel.replace(/^./, (first) => first.toUpperCase())}
                  hint={bucket === "day" ? "Per day" : "Per hour"}
                  bucket={bucket}
                  series={series ?? []}
                  ranked={ranked}
                  hidden={hidden}
                  showRequests={requestsOn}
                  showCost={costOn}
                  onToggle={toggleModel}
                />
              </>
            )}
          </Panel>
          <div className="overview-side">
            <LiveFeed />
            <QuotaPanel quota={quota} burn={dailyBurn(quotaHistory, copilot, quota)} />
            {gateways.map((gateway) => (
              <GatewayQuotaPanel key={gateway.report.profile} label={gateway.label} report={gateway.report} />
            ))}
            <TopModels models={snapshot.models} totalRequests={snapshot.overview.requests} />
          </div>
        </div>
      ) : null}

      {historyOff ? (
        <p className="note" role="status">
          Persistence is off. Set <code>LLM_HUB_PERSISTENT=true</code> to record usage history.
        </p>
      ) : (
        <Panel
          title="Recent requests"
          sub={formatNumber(rows.length)}
          className="recent-requests"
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
          <div className="table-scroll">
            <table className="table">
              <thead>
                <tr>
                  <th>Time</th>
                  <th>Model</th>
                  <th>Client</th>
                  <th>Status</th>
                  <th className="num">TTFT</th>
                  <th className="num">Latency</th>
                  <th className="num">Tokens in / out</th>
                  <th className="num">Cost</th>
                </tr>
              </thead>
              <tbody>
                {pageRows.length === 0 ? (
                  <tr>
                    <td colSpan={8} className="dim">
                      No requests recorded yet.
                    </td>
                  </tr>
                ) : (
                  pageRows.map((row) => (
                    <tr key={rowKey(row)} className={freshKeys.has(rowKey(row)) ? "row-new" : undefined}>
                      <td className="mono nowrap">{formatDateTime(row.ts_ms)}</td>
                      <td className="mono">
                        <ModelTag colorKey={shortModel(row.model)}><ModelName id={row.model} profile={row.profile} /></ModelTag>
                      </td>
                      <td className="client" title={row.client ?? undefined}>
                        {row.client ?? <span className="dim">—</span>}
                      </td>
                      <td>
                        <Pill tone={statusTone(row)} title={row.error ?? undefined}>
                          {row.status}
                        </Pill>
                      </td>
                      <td className="num">
                        <Heat level={ttftHeat(row.ttft_ms ?? 0)}>{formatMs(row.ttft_ms ?? 0)}</Heat>
                      </td>
                      <td className="num">
                        <Heat level={latencyHeat(row.latency_ms)}>{formatMs(row.latency_ms)}</Heat>
                      </td>
                      <td className="num nowrap">
                        {formatNumber(row.tokens_in)} / {formatNumber(row.tokens_out)}
                      </td>
                      <td className="num">{formatUsd(row.cost_usd)}</td>
                    </tr>
                  ))
                )}
              </tbody>
            </table>
          </div>
        </Panel>
      )}
    </section>
  );
}
