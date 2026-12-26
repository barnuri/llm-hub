import { useCallback, useEffect, useMemo, useState } from "react";

import { ModelIcon } from "../components/ModelIcon";
import { Panel } from "../components/Panel";
import { Pill } from "../components/Pill";
import { api } from "../lib/api";
import "../styles/screens/availability.css";

interface HiddenModel {
  readonly id: string;
  readonly reason: string;
}

interface Quota {
  readonly unit: string;
  readonly remaining: number | null;
  readonly limit: number | null;
  readonly resetAt: string | null;
}

interface Cooldown {
  readonly reason: string;
  readonly untilMs: number;
  readonly budget: boolean;
}

interface ProfileAvailability {
  readonly profile: string;
  readonly label: string;
  readonly available: readonly string[];
  readonly hidden: readonly HiddenModel[];
  readonly quotas: readonly Quota[];
  readonly cooldown: Cooldown | null;
  readonly error: string | null;
}

interface AvailabilityResponse {
  readonly profiles: readonly ProfileAvailability[];
}

interface Change {
  readonly beforeAvailable: number;
  readonly beforeHidden: number;
  readonly afterAvailable: number;
  readonly afterHidden: number;
  readonly error: string | null;
}

const ALL = "__all__";

function errorText(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

function formatReset(resetAt: string | null): string {
  if (resetAt === null) return "reset unknown";
  const date = new Date(resetAt);
  return Number.isNaN(date.getTime()) ? "reset unknown" : `resets ${date.toLocaleString()}`;
}

function formatQuota(quota: Quota): string {
  const left = quota.remaining === null ? "unknown" : quota.remaining.toLocaleString();
  const limit = quota.limit === null ? "unknown" : quota.limit.toLocaleString();
  return `${left} / ${limit} ${quota.unit} left`;
}

function formatUntil(untilMs: number): string {
  return Number.isFinite(untilMs) && untilMs > 0 ? new Date(untilMs).toLocaleString() : "unknown";
}

function matches(profile: ProfileAvailability, needle: string): boolean {
  return (
    profile.label.toLowerCase().includes(needle) ||
    profile.profile.toLowerCase().includes(needle) ||
    profile.available.some((id) => id.toLowerCase().includes(needle)) ||
    profile.hidden.some((h) => h.id.toLowerCase().includes(needle) || h.reason.toLowerCase().includes(needle))
  );
}

export function AvailabilityScreen() {
  const [data, setData] = useState<readonly ProfileAvailability[] | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [changes, setChanges] = useState<Readonly<Record<string, Change>>>({});
  const [query, setQuery] = useState("");

  const load = useCallback(() => {
    api<AvailabilityResponse>("/api/models/availability")
      .then((body) => {
        setData(body.profiles);
        setLoadError(null);
      })
      .catch((err: unknown) => setLoadError(errorText(err)));
  }, []);

  useEffect(load, [load]);

  const recheck = async (profile: string | null, reset: boolean) => {
    const key = profile ?? ALL;
    setBusy(key);
    const before = new Map((data ?? []).map((p) => [p.profile, p]));
    try {
      const body = await api<AvailabilityResponse>("/api/models/availability/recheck", {
        method: "POST",
        body: JSON.stringify({ profile, reset }),
      });
      const next: Record<string, Change> = profile === null ? {} : { ...changes };
      for (const after of body.profiles) {
        const prev = before.get(after.profile);
        next[after.profile] = {
          beforeAvailable: prev?.available.length ?? 0,
          beforeHidden: prev?.hidden.length ?? 0,
          afterAvailable: after.available.length,
          afterHidden: after.hidden.length,
          error: after.error,
        };
      }
      setChanges(next);
      setData((current) => {
        const merged = new Map((current ?? []).map((p) => [p.profile, p]));
        for (const p of body.profiles) merged.set(p.profile, p);
        return profile === null ? body.profiles : [...merged.values()];
      });
      setLoadError(null);
    } catch (err) {
      const message = errorText(err);
      setChanges((current) => ({
        ...current,
        [profile ?? ALL]: { beforeAvailable: 0, beforeHidden: 0, afterAvailable: 0, afterHidden: 0, error: message },
      }));
    } finally {
      setBusy(null);
    }
  };

  const needle = query.trim().toLowerCase();
  const shown = useMemo(
    () => [...(data ?? [])].filter((p) => needle === "" || matches(p, needle)).sort((a, b) => a.label.localeCompare(b.label)),
    [data, needle],
  );
  const totalAvailable = (data ?? []).reduce((n, p) => n + p.available.length, 0);
  const totalHidden = (data ?? []).reduce((n, p) => n + p.hidden.length, 0);
  const allChange = changes[ALL];
  const working = busy !== null;

  return (
    <div className="availability">
      <Panel
        title="Model availability"
        sub={data ? `${data.length} profiles · ${totalAvailable} available · ${totalHidden} hidden` : "loading"}
        actions={
          <button type="button" className="btn primary" onClick={() => void recheck(null, false)} disabled={working}>
            {busy === ALL ? "Rechecking all…" : "Recheck all"}
          </button>
        }
      >
        <div className="availability-toolbar">
          <label className="sr-only" htmlFor="availability-search">
            Search profiles and models
          </label>
          <input
            id="availability-search"
            className="input search"
            type="search"
            placeholder="Search provider, model or reason"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
          />
        </div>
        {loadError ? (
          <p className="availability-error" role="alert">
            Could not read /api/models/availability: {loadError}
          </p>
        ) : null}
        {allChange?.error ? (
          <p className="availability-error" role="alert">
            Recheck all failed: {allChange.error}
          </p>
        ) : null}
        <div role="status" className="sr-only">
          {working ? "Rechecking" : ""}
        </div>
        {data !== null && data.length === 0 ? <p className="muted">No profiles report availability.</p> : null}
        {data !== null && data.length > 0 && shown.length === 0 ? <p className="muted">Nothing matches “{query}”.</p> : null}
      </Panel>
      {shown.map((p) => {
        const change = changes[p.profile];
        const budget = p.cooldown?.budget === true;
        return (
          <Panel
            key={p.profile}
            className="availability-profile"
            title={p.label}
            sub={`${p.available.length} available · ${p.hidden.length} hidden`}
            actions={
              <>
                <button
                  type="button"
                  className="btn small"
                  onClick={() => void recheck(p.profile, false)}
                  disabled={working}
                  aria-label={`Recheck ${p.label}`}
                >
                  {busy === p.profile ? "Rechecking…" : "Recheck"}
                </button>
                {budget ? (
                  <button
                    type="button"
                    className="btn small"
                    onClick={() => void recheck(p.profile, true)}
                    disabled={working}
                    aria-label={`Reset cooldown and recheck ${p.label}`}
                  >
                    Reset cooldown &amp; recheck
                  </button>
                ) : null}
              </>
            }
          >
            {p.error ? (
              <p className="availability-error" role="alert">
                {p.label} unavailable: {p.error}
              </p>
            ) : null}
            {change ? (
              <p className="availability-change" aria-live="polite">
                {change.error ? (
                  <>Recheck failed: {change.error}</>
                ) : (
                  <>
                    Available {change.beforeAvailable} → {change.afterAvailable} · hidden {change.beforeHidden} →{" "}
                    {change.afterHidden}
                  </>
                )}
              </p>
            ) : null}
            <div className="availability-meta">
              {p.quotas.length === 0 ? <Pill title="The provider reports no quota">quota unknown</Pill> : null}
              {p.quotas.map((q) => (
                <Pill key={q.unit} tone={q.remaining === 0 ? "warn" : "neutral"} title={formatReset(q.resetAt)}>
                  {formatQuota(q)} · {formatReset(q.resetAt)}
                </Pill>
              ))}
              {p.cooldown ? (
                <Pill tone="warn" title="Cooldown">
                  Cooldown: {p.cooldown.reason} · until {formatUntil(p.cooldown.untilMs)}
                </Pill>
              ) : null}
            </div>
            <h3 className="availability-sub">Available ({p.available.length})</h3>
            {p.available.length === 0 ? (
              <p className="muted">No available models.</p>
            ) : (
              <ul className="availability-ids">
                {p.available.map((id) => (
                  <li key={id} className="mono model-inline">
                    <ModelIcon id={id} />
                    {id}
                  </li>
                ))}
              </ul>
            )}
            <h3 className="availability-sub">Hidden ({p.hidden.length})</h3>
            {p.hidden.length === 0 ? (
              <p className="muted">No hidden models.</p>
            ) : (
              <div className="table-scroll">
                <table className="table">
                  <thead>
                    <tr>
                      <th>Model</th>
                      <th>Reason</th>
                    </tr>
                  </thead>
                  <tbody>
                    {p.hidden.map((h) => (
                      <tr key={h.id}>
                        <td className="mono model-inline"><ModelIcon id={h.id} />{h.id}</td>
                        <td>{h.reason}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </Panel>
        );
      })}
    </div>
  );
}
