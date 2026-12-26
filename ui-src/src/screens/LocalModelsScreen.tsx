import { useCallback, useEffect, useState } from "react";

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
  readonly onDownload: (key: string) => void;
}

function Suggestions({ models, onDownload }: SuggestionsProps) {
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
            <th className="num">Quality</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {models.map((model) => {
            const fit = fitBadge(model.placement);
            const speed = speedBadge(model.speed);
            return (
              <tr key={model.key}>
                <td>
                  <span className="mono">{model.key}</span>
                  {model.chat_only ? (
                    <>
                      {" "}
                      <Pill title="No coding benchmark: ranked by its chat score">chat only</Pill>
                    </>
                  ) : null}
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
                <td className="num">{model.quality.toFixed(1)}</td>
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
    </div>
  );
}

export function LocalModelsScreen() {
  const [hardware, setHardware] = useState<LocalHardware | null>(null);
  const [hardwareError, setHardwareError] = useState<string | null>(null);
  const [models, setModels] = useState<readonly LocalRecommendation[] | null>(null);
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
      setModels(body.models);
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
      <Panel title="Suggested models" sub="Best first, for this machine">
        {modelsError ? (
          <p className="local-models-error" role="alert">
            Could not read /api/local/recommend: {modelsError}
          </p>
        ) : null}
        {models === null && !modelsError ? <p className="muted">Ranking models…</p> : null}
        {models !== null && models.length === 0 ? <p className="muted">No ranked model fits this machine.</p> : null}
        {models !== null && models.length > 0 ? (
          <Suggestions models={models} onDownload={(term) => setPrefill({ term })} />
        ) : null}
      </Panel>
      <LocalDownloads profiles={hardware?.local_profiles ?? null} prefill={prefill} />
    </div>
  );
}
