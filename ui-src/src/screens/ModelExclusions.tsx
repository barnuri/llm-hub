import { useMemo, useState } from "react";

import { ModelName } from "../components/ModelName";
import { Panel } from "../components/Panel";
import { Pill } from "../components/Pill";
import { Segmented } from "../components/Segmented";
import { globMatches } from "../lib/glob";
import type { HubModel, ProfileRow } from "../lib/types";

type ResultFilter = "all" | "excluded" | "available";

const FILTERS: readonly { readonly value: ResultFilter; readonly label: string }[] = [
  { value: "all", label: "All" },
  { value: "excluded", label: "Excluded" },
  { value: "available", label: "Available" },
];

interface RuleRow {
  readonly profile: ProfileRow;
  readonly glob: string;
  readonly count: number;
}

interface ResultRow {
  readonly model: HubModel;
  readonly profile: ProfileRow;
  readonly matching: readonly string[];
}

interface ModelExclusionsProps {
  readonly profiles: readonly ProfileRow[];
  readonly models: readonly HubModel[];
}

export function ModelExclusions({ profiles, models }: ModelExclusionsProps) {
  const [filter, setFilter] = useState<ResultFilter>("all");
  const { rules, results } = useMemo(() => {
    const names = new Map(profiles.map((profile) => [profile.name, profile]));
    const results: ResultRow[] = models.flatMap((model) => {
      const profile = names.get(model.id.split("/")[0] ?? "");
      if (!profile) {
        return [];
      }
      const bareId = model.id.slice(profile.name.length + 1).replace(/\[(?:[1-9]\d*)(?:[kKmM])\]$/, "");
      const matching = profile.exclude_models.filter((glob) => globMatches(glob, bareId));
      return [{ model, profile, matching }];
    });
    const rules: RuleRow[] = profiles.flatMap((profile) =>
      profile.exclude_models.map((glob) => ({
        profile,
        glob,
        count: results.filter((result) => result.profile.name === profile.name && result.matching.includes(glob)).length,
      })),
    );
    return { rules, results };
  }, [profiles, models]);

  const visible = results.filter((row) => {
    if (filter === "excluded") {
      return row.model.llm_hub_excluded;
    }
    if (filter === "available") {
      return !row.model.llm_hub_excluded;
    }
    return true;
  });
  const excludedCount = results.filter((row) => row.model.llm_hub_excluded).length;

  return (
    <div className="models-exclusions">
      <Panel title="Profile exclusion rules" sub={`${rules.length} rule${rules.length === 1 ? "" : "s"} across ${profiles.length} profiles`}>
        <p className="note">Globs match model IDs within their profile. Excluded models are hidden from clients and requests to them are refused. Smart Auto sees only the remaining models.</p>
        {rules.length === 0 ? (
          <p className="note">No profile exclusion rules. Add them in the profile editor.</p>
        ) : (
          <div className="table-scroll">
            <table className="table">
              <thead><tr><th>Profile</th><th>Exclude glob</th><th className="num">Listed matches</th></tr></thead>
              <tbody>
                {rules.map(({ profile, glob, count }) => (
                  <tr key={`${profile.name}/${glob}`}>
                    <td>{profile.label}</td>
                    <td className="mono">{glob}</td>
                    <td className="num">{count}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </Panel>
      <Panel title="Results" sub={`${excludedCount} excluded · ${results.length - excludedCount} available`}>
        <div className="models-exclusions-toolbar">
          <Segmented label="Filter exclusion results" options={FILTERS} value={filter} onChange={setFilter} />
        </div>
        {visible.length === 0 ? (
          <p className="note">No models match this filter.</p>
        ) : (
          <div className="table-scroll models-exclusions-scroll">
            <table className="table">
              <thead><tr><th>Model ID</th><th>Profile</th><th>Result</th><th>Matching rule</th></tr></thead>
              <tbody>
                {visible.map(({ model, profile, matching }) => (
                  <tr key={model.id}>
                    <td className="mono"><ModelName id={model.id} /></td>
                    <td>{profile.label}</td>
                    <td><Pill tone={model.llm_hub_excluded ? "neutral" : "ok"}>{model.llm_hub_excluded ? "Excluded" : "Available"}</Pill></td>
                    <td className="mono dim">{matching.length > 0 ? matching.join(", ") : "—"}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </Panel>
    </div>
  );
}
