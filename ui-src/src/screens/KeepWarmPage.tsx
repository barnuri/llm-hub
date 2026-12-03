import { useEffect, useState } from "react";

import { Modal } from "../components/Modal";
import { ModelName } from "../components/ModelName";
import { Panel } from "../components/Panel";
import { Pill } from "../components/Pill";
import { api } from "../lib/api";
import { errorText, formatDateTime, formatNumber, formatUsd } from "../lib/format";
import { useLive } from "../lib/live";
import { navigate } from "../lib/router";
import { fetchSessions, formatDuration, sessionName } from "../lib/sessions";

const SECOND_MS = 1000;
const UNSET = "—";

interface KeepWarmStream {
  readonly worker: string;
  readonly stream: string;
  readonly profile: string;
  readonly model: string;
  readonly idle_secs: number;
  readonly last_ping_secs_ago: number | null;
  readonly next_ping_in_secs: number;
  readonly ping_in_flight: boolean;
  readonly pings: number;
  readonly ping_cost_usd: number;
  readonly cached_tokens: number;
  readonly body_bytes: number;
  readonly held: string | null;
}

interface KeepWarmPing {
  readonly ts_ms: number;
  readonly worker: string;
  readonly stream: string;
  readonly model: string;
  readonly ok: boolean;
  readonly cost_usd: number;
}

interface KeepWarmSnapshot {
  readonly streams: readonly KeepWarmStream[];
  readonly history: readonly KeepWarmPing[];
  readonly pings: number;
  readonly ping_cost_usd: number;
}

function secs(value: number): string {
  return formatDuration(value * SECOND_MS);
}

function shortKey(key: string): string {
  return key.length > 12 ? `${key.slice(0, 12)}…` : key;
}

function statusPill(stream: KeepWarmStream) {
  if (stream.ping_in_flight) {
    return <Pill tone="info">pinging</Pill>;
  }
  if (stream.held) {
    return <Pill tone="warn">{stream.held.replace(/^held_/, "").replaceAll("_", " ")}</Pill>;
  }
  return <Pill tone="ok" dot>active</Pill>;
}

/** Live keep-warm streams with a kill button, and the pings sent since the hub started. */
export function KeepWarmPage() {
  const [snapshot, setSnapshot] = useState<KeepWarmSnapshot | null>(null);
  const [titles, setTitles] = useState<ReadonlyMap<string, string>>(new Map());
  const [error, setError] = useState<string | null>(null);
  const [kill, setKill] = useState<KeepWarmStream | null>(null);
  const { tick } = useLive();
  const [reload, setReload] = useState(0);

  useEffect(() => {
    let cancelled = false;
    api<KeepWarmSnapshot>("/api/keep-warm/streams")
      .then((body) => {
        if (!cancelled) {
          setError(null);
          setSnapshot(body);
        }
      })
      .catch((err: unknown) => {
        if (!cancelled) {
          setError(errorText(err));
        }
      });
    return () => {
      cancelled = true;
    };
  }, [tick, reload]);

  useEffect(() => {
    // Session names need persistence. Without them the page shows the session key.
    fetchSessions("30d")
      .then((list) => setTitles(new Map(list.sessions.map((session) => [session.worker, sessionName(session)]))))
      .catch(() => undefined);
  }, []);

  const confirmKill = async () => {
    const target = kill;
    setKill(null);
    if (!target) {
      return;
    }
    try {
      await api(
        `/api/keep-warm/kill?worker=${encodeURIComponent(target.worker)}&stream=${encodeURIComponent(target.stream)}`,
        { method: "POST" },
      );
      setReload((count) => count + 1);
    } catch (err) {
      setError(errorText(err));
    }
  };

  const sessionCell = (worker: string) => (
    <button type="button" className="btn small mono" title={worker} onClick={() => navigate(`/sessions/${encodeURIComponent(worker)}`)}>
      {titles.get(worker) ?? shortKey(worker)}
    </button>
  );

  return (
    <section className="tab active" aria-busy={snapshot === null && !error}>
      <div className="toolbar">
        <button type="button" className="btn small" onClick={() => navigate("/overview")}>
          Back to overview
        </button>
      </div>
      <p className="dim">
        Idle streams that the hub pings to keep the prompt cache warm. History is kept in memory since the hub started.
        A killed stream is pinged again after its session sends the next request.
      </p>
      {error ? (
        <p className="note" role="status">
          {error}
        </p>
      ) : null}
      {snapshot ? (
        <>
          <Panel
            title="Active streams"
            sub={`${formatNumber(snapshot.streams.length)} kept · ${formatNumber(snapshot.pings)} pings · ${formatUsd(snapshot.ping_cost_usd)} ping cost`}
          >
            {snapshot.streams.length === 0 ? (
              <p className="note">No stream is kept right now.</p>
            ) : (
              <div className="table-scroll">
                <table className="table">
                  <thead>
                    <tr>
                      <th>Status</th>
                      <th>Session</th>
                      <th>Model</th>
                      <th>Idle</th>
                      <th>Last ping</th>
                      <th>Next ping</th>
                      <th>Pings</th>
                      <th>Cost</th>
                      <th>Cached tokens</th>
                      <th>Body</th>
                      <th />
                    </tr>
                  </thead>
                  <tbody>
                    {snapshot.streams.map((stream) => (
                      <tr key={`${stream.worker}/${stream.stream}`}>
                        <td>{statusPill(stream)}</td>
                        <td>
                          {sessionCell(stream.worker)}
                          <div className="dim mono" title={stream.stream}>
                            stream {shortKey(stream.stream)}
                          </div>
                        </td>
                        <td>
                          <ModelName id={stream.model} profile={stream.profile} />
                        </td>
                        <td>{secs(stream.idle_secs)}</td>
                        <td>{stream.last_ping_secs_ago === null ? UNSET : `${secs(stream.last_ping_secs_ago)} ago`}</td>
                        <td>{stream.next_ping_in_secs === 0 ? "due" : `in ${secs(stream.next_ping_in_secs)}`}</td>
                        <td>{formatNumber(stream.pings)}</td>
                        <td>{formatUsd(stream.ping_cost_usd)}</td>
                        <td>{formatNumber(stream.cached_tokens)}</td>
                        <td>{formatNumber(Math.round(stream.body_bytes / 1024))} KB</td>
                        <td>
                          <button type="button" className="btn small danger" onClick={() => setKill(stream)}>
                            Kill
                          </button>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </Panel>

          <Panel title="Ping history" sub={`last ${formatNumber(snapshot.history.length)} pings, newest first`}>
            {snapshot.history.length === 0 ? (
              <p className="note">No ping since the hub started.</p>
            ) : (
              <div className="table-scroll">
                <table className="table">
                  <thead>
                    <tr>
                      <th>Time</th>
                      <th>Result</th>
                      <th>Session</th>
                      <th>Model</th>
                      <th>Cost</th>
                    </tr>
                  </thead>
                  <tbody>
                    {snapshot.history.map((ping) => (
                      <tr key={`${ping.ts_ms}/${ping.worker}/${ping.stream}`}>
                        <td>{formatDateTime(ping.ts_ms)}</td>
                        <td>{ping.ok ? <Pill tone="ok">ok</Pill> : <Pill tone="danger">failed, stream dropped</Pill>}</td>
                        <td>{sessionCell(ping.worker)}</td>
                        <td>
                          <ModelName id={ping.model} />
                        </td>
                        <td>{formatUsd(ping.cost_usd)}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </Panel>
        </>
      ) : null}

      {kill ? (
        <Modal title="Kill keep-warm stream" confirmLabel="Kill" danger onConfirm={() => void confirmKill()} onCancel={() => setKill(null)}>
          <p>
            Stop pinging this stream. Its prompt cache can expire, so the session's next request may pay a cache write.
          </p>
        </Modal>
      ) : null}
    </section>
  );
}
