import { useCallback, useEffect, useState } from "react";

import { ModelIcon } from "../components/ModelIcon";
import { Panel } from "../components/Panel";
import { Pill } from "../components/Pill";
import { api } from "../lib/api";
import { errorText } from "../lib/format";
import { fitBadge, formatGb, gpuMemoryLabel, recommendPath, speedBadge } from "../lib/localModels";
import type { LocalHardware, LocalRecommendation, LocalRecommendResponse } from "../lib/types";
import "../styles/screens/local-models.css";
import { LocalDownloads, type SearchPrefill } from "./LocalDownloads";

function HardwareFacts({ hardware }: { readonly hardware: LocalHardware }) {
  const facts: readonly (readonly [string, string])[] = [
    ["CPU", `${hardware.cpu_name ?? "unknown"} (${hardware.cpus} threads)`],
    ["GPU", hardware.gpu_name ?? "unknown"],
    ["RAM", formatGb(hardware.ram_gb)],
    ["GPU memory", gpuMemoryLabel(hardware)],
    ["Free disk", formatGb(hardware.disk_free_gb)],
  ];
  return (
    <dl className="local-models-facts">
      {facts.map(([label, value]) => (
        <div key={label}>
          <dt>{label}</dt>
          <dd title={label === "Free disk" ? (hardware.disk_path ?? undefined) : undefined}>{value}</dd>
        </div>
      ))}
    </dl>
  );
}

interface SuggestionsProps {
  readonly models: readonly LocalRecommendation[];
  readonly score: "agent_quality" | "chat_quality";
  readonly onDownload: (key: string) => void;
}

/** Rows shown before the list is expanded. */
const TOP_PICKS = 5;

function Suggestions({ models, score, onDownload }: SuggestionsProps) {
  const [all, setAll] = useState(false);
  return (
    <div className="table-scroll">
      <table className="table">
        <thead>
          <tr>
            <th>Model</th>
            <th>Quant</th>
            <th className="num">Size</th>
            <th>Fit</th>
            <th>Speed</th>
            <th className="num">Score</th>
            <th>Good for</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {models.slice(0, all ? models.length : TOP_PICKS).map((model) => {
            const fit = fitBadge(model.placement);
            const speed = speedBadge(model.speed);
            return (
              <tr key={model.key}>
                <td>
                  <span className="mono model-inline">
                    <ModelIcon id={model.key} />
                    {model.key}
                  </span>
                </td>
                <td className="mono">{model.quant}</td>
                <td className="num">{formatGb(model.size_gb)}</td>
                <td>
                  <Pill tone={fit.tone}>{fit.label}</Pill>
                </td>
                <td>
                  <Pill tone={speed.tone} title="Estimate, not a measurement">
                    {speed.label}
                  </Pill>{" "}
                  <span className="muted">~{Math.round(model.tokens_per_second)} tok/s</span>
                </td>
                <td className="num">{model[score]?.toFixed(1)}</td>
                <td className="muted">{model.good_for}</td>
                <td>
                  <button
                    type="button"
                    className="btn small"
                    aria-label={`Download ${model.key}`}
                    onClick={() => onDownload(model.key)}
                  >
                    Download
                  </button>
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
      {models.length > TOP_PICKS ? (
        <button type="button" className="btn small" aria-expanded={all} onClick={() => setAll(!all)}>
          {all ? "Show fewer" : `Show all ${models.length}`}
        </button>
      ) : null}
    </div>
  );
}

interface SuggestionPanelsProps {
  readonly suggestions: LocalRecommendResponse | null;
  readonly error: string | null;
  readonly onDownload: (key: string) => void;
}

export function SuggestionPanels({ suggestions, error, onDownload }: SuggestionPanelsProps) {
  const failed = error ? (
    <p className="local-models-error" role="alert">
      Could not read /api/local/recommend: {error}
    </p>
  ) : null;
  if (!suggestions) {
    return <Panel title="Suggested models">{failed ?? <p className="muted">Ranking models…</p>}</Panel>;
  }
  const { coding_agent: agents, coding_agent_note: note, models } = suggestions;
  return (
    <>
      <Panel title="Coding agent" sub="Best first by LMArena coding score, for this machine">
        {failed}
        {note ? (
          <p className="local-models-error" role="status">
            {note}
          </p>
        ) : (
          <Suggestions models={agents} score="agent_quality" onDownload={onDownload} />
        )}
      </Panel>
      <Panel title="Chat and simple tasks" sub="Best first by chat score, for this machine">
        {models.length === 0 ? (
          <p className="muted">No ranked model fits this machine.</p>
        ) : (
          <Suggestions models={models} score="chat_quality" onDownload={onDownload} />
        )}
      </Panel>
    </>
  );
}

export function LocalModelsScreen() {
  const [hardware, setHardware] = useState<LocalHardware | null>(null);
  const [hardwareError, setHardwareError] = useState<string | null>(null);
  const [suggestions, setSuggestions] = useState<LocalRecommendResponse | null>(null);
  const [modelsError, setModelsError] = useState<string | null>(null);
  const [prefill, setPrefill] = useState<SearchPrefill | null>(null);

  const load = useCallback(async () => {
    let diskFreeGb: number | null = null;
    try {
      const body = await api<LocalHardware>("/api/local/hardware");
      diskFreeGb = body.disk_free_gb;
      setHardware(body);
      setHardwareError(null);
    } catch (err) {
      setHardwareError(errorText(err));
    }
    try {
      const body = await api<LocalRecommendResponse>(recommendPath(diskFreeGb));
      setSuggestions(body);
      setModelsError(null);
    } catch (err) {
      setModelsError(errorText(err));
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  return (
    <div className="local-models">
      <Panel title="This machine">
        {hardwareError ? (
          <p className="local-models-error" role="alert">
            Could not read /api/local/hardware: {hardwareError}
          </p>
        ) : null}
        {hardware ? <HardwareFacts hardware={hardware} /> : null}
        {!hardware && !hardwareError ? <p className="muted">Reading hardware…</p> : null}
      </Panel>
      <SuggestionPanels suggestions={suggestions} error={modelsError} onDownload={(term) => setPrefill({ term })} />
      <LocalDownloads profiles={hardware?.local_profiles ?? null} prefill={prefill} />
    </div>
  );
}
