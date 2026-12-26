import { useCallback, useEffect, useState } from "react";

import { ModelList } from "../components/ModelIcon";
import { ModelName } from "../components/ModelName";
import { Panel } from "../components/Panel";
import { api } from "../lib/api";

interface RankScore {
  readonly source: string;
  readonly name: string | null;
  readonly metric: string | null;
  readonly score: number | null;
  readonly date: string | null;
  readonly age_days: number | null;
}

interface RankedModel {
  readonly id: string;
  readonly key: string;
  readonly rank: number;
  readonly composite: number;
  readonly scores: readonly RankScore[];
  readonly age_days: number | null;
}

interface RankSource {
  readonly id: string;
  readonly name: string;
  readonly url: string;
  readonly metric: string;
  readonly status: string;
  readonly note: string | null;
  readonly fetched: string | null;
  readonly age_days: number | null;
}

interface Rankings {
  readonly generated: string | null;
  readonly origin: string;
  readonly sources: readonly RankSource[];
  readonly models: readonly RankedModel[];
  readonly unmatched: readonly string[];
}

/** Optional keys of the ranking fetcher. The hub never stores or shows their values. */
const KEY_CARDS = [
  { name: "Artificial Analysis API key", env: "ARTIFICIAL_ANALYSIS_API_KEY", source: "artificial-analysis-intelligence-index", url: "https://artificialanalysis.ai/data-api" },
  { name: "Hugging Face token", env: "HF_TOKEN", source: "hf-open-llm-leaderboard", url: "https://huggingface.co/settings/tokens" },
] as const;

function age(days: number | null): string {
  if (days === null) return "-";
  return days === 0 ? "today" : `${days} d`;
}

export function RankingsScreen() {
  const [data, setData] = useState<Rankings | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);

  const load = useCallback(() => {
    setLoading(true);
    api<Rankings>("/api/rankings")
      .then((body) => {
        setData(body);
        setError(null);
      })
      .catch((e: unknown) => setError(e instanceof Error ? e.message : String(e)))
      .finally(() => setLoading(false));
  }, []);

  useEffect(load, [load]);

  const sourceOf = (id: string) => data?.sources.find((s) => s.id === id);

  return (
    <div className="rankings">
      <Panel
        title="Model rankings"
        sub={data ? `data ${data.generated ?? "?"} (${data.origin}) · ${data.models.length} hub models ranked` : "loading"}
        actions={
          <button type="button" className="btn" onClick={load} disabled={loading}>
            {loading ? "Refreshing" : "Refresh now"}
          </button>
        }
      >
        {error ? <p className="muted">Could not read /api/rankings: {error}</p> : null}
        <p className="muted">
          Scores are 0 to 100 per source. The composite is the weighted quality Smart Auto routes by, inside the same quota and data-policy rules.
          New data: run <code>node scripts/fetch-benchmarks.mjs</code> and PUT it to <code>/api/benchmarks</code>; this page reads it at once.
        </p>
        <table className="table">
          <thead>
            <tr>
              <th>Rank</th>
              <th>Model</th>
              <th>Composite</th>
              <th>Sources</th>
              <th>Age</th>
            </tr>
          </thead>
          <tbody>
            {data?.models.map((m) => (
              <tr key={m.id}>
                <td>{m.rank}</td>
                <td title={`leaderboard key ${m.key}`}><ModelName id={m.id} /></td>
                <td>{m.composite.toFixed(1)}</td>
                <td>
                  {m.scores.map((s) => (
                    <span key={s.source} className="chip" title={`${s.name ?? s.source}: ${s.metric ?? ""} (${s.date ?? ""})`}>
                      {s.source} {s.score?.toFixed(0) ?? "-"}
                    </span>
                  ))}
                </td>
                <td>{age(m.age_days)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </Panel>
      <Panel title="Sources">
        <table className="table">
          <thead>
            <tr>
              <th>Source</th>
              <th>Metric</th>
              <th>Status</th>
              <th>Fetched</th>
            </tr>
          </thead>
          <tbody>
            {data?.sources.map((s) => (
              <tr key={s.id}>
                <td>
                  <a href={s.url} target="_blank" rel="noreferrer">
                    {s.name}
                  </a>
                </td>
                <td>{s.metric}</td>
                <td title={s.note ?? ""}>{s.status}</td>
                <td>
                  {s.fetched ?? "-"} ({age(s.age_days)})
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </Panel>
      <Panel title="Ranking keys" sub="optional; values are never shown">
        <div className="cards">
          {KEY_CARDS.map((card) => {
            const ok = sourceOf(card.source)?.status === "ok";
            return (
              <div key={card.env} className="card">
                <strong>{card.name}</strong>
                <div className="muted">env {card.env}</div>
                <div>{ok ? "in use (source ok)" : "owner adds key"}</div>
                <a href={card.url} target="_blank" rel="noreferrer">
                  get a key
                </a>
              </div>
            );
          })}
        </div>
      </Panel>
      <Panel title="Unmatched hub models" sub={`${data?.unmatched.length ?? 0} with no leaderboard row`}>
        <p className="muted"><ModelList ids={data?.unmatched ?? []} /></p>
      </Panel>
    </div>
  );
}
