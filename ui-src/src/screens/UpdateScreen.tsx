import { useCallback, useEffect, useState } from "react";

import { Checkbox } from "../components/Checkbox";
import { Disclosure } from "../components/Disclosure";
import { Panel } from "../components/Panel";
import { Pill } from "../components/Pill";
import { Select } from "../components/Select";
import { api } from "../lib/api";
import { formatDate } from "../lib/format";
import type { UpdateStatus } from "../lib/types";
import "../styles/screens/update.css";

interface UpdateScreenProps {
  readonly onToast: (message: string, isError?: boolean) => void;
}

const CUSTOM = "custom";
const PRESET_LABELS: Readonly<Record<string, string>> = {
  "1h": "Every 1 hour",
  "6h": "Every 6 hours",
  "12h": "Every 12 hours",
  "24h": "Daily",
};

function scheduleChoice(schedule: string, presets: readonly string[]): string {
  return presets.includes(schedule) ? schedule : CUSTOM;
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export function UpdateScreen({ onToast }: UpdateScreenProps) {
  const [status, setStatus] = useState<UpdateStatus | null>(null);
  const [busy, setBusy] = useState<"check" | "install" | "schedule" | null>(null);
  const [schedule, setSchedule] = useState(CUSTOM);
  const [customCron, setCustomCron] = useState("");
  const [scheduleError, setScheduleError] = useState<string | null>(null);

  const acceptStatus = useCallback((next: UpdateStatus) => {
    setStatus(next);
    const choice = scheduleChoice(next.schedule, next.schedule_presets);
    setSchedule(choice);
    setCustomCron(choice === CUSTOM ? next.schedule : "");
  }, []);

  const load = useCallback(() => {
    api<UpdateStatus>("/api/update")
      .then(acceptStatus)
      .catch((error: unknown) => onToast(errorMessage(error), true));
  }, [acceptStatus, onToast]);

  useEffect(load, [load]);

  const setAuto = async (enabled: boolean) => {
    try {
      acceptStatus(
        await api<UpdateStatus>("/api/update/auto", {
          method: "POST",
          body: JSON.stringify({ enabled }),
        }),
      );
      onToast(enabled ? "Automatic updates enabled" : "Automatic updates disabled");
    } catch (error) {
      onToast(errorMessage(error), true);
    }
  };

  const saveSchedule = async (value: string) => {
    setBusy("schedule");
    setScheduleError(null);
    try {
      acceptStatus(
        await api<UpdateStatus>("/api/update/schedule", {
          method: "POST",
          body: JSON.stringify({ schedule: value }),
        }),
      );
      onToast("Update schedule saved");
    } catch (error) {
      const message = errorMessage(error);
      setScheduleError(message);
      onToast(message, true);
    } finally {
      setBusy(null);
    }
  };

  const check = async (install: boolean) => {
    setBusy(install ? "install" : "check");
    try {
      const next = await api<UpdateStatus>(install ? "/api/update/install" : "/api/update/check", {
        method: "POST",
      });
      acceptStatus(next);
      onToast(next.last_result?.message ?? (install ? "Install started" : "Update check finished"), next.last_result?.kind === "failed");
    } catch (error) {
      onToast(errorMessage(error), true);
    } finally {
      setBusy(null);
    }
  };

  if (status === null) {
    return <div className="skeleton update-skeleton" aria-label="Loading update settings" />;
  }

  const locked = status.readonly || status.auto_update_overridden_by_env;
  const scheduleLocked = status.readonly || status.schedule_overridden_by_env;
  const options = [
    ...status.schedule_presets.map((preset) => ({ value: preset, label: PRESET_LABELS[preset] ?? preset })),
    { value: CUSTOM, label: "Custom cron" },
  ];
  const installable = status.source_install || (status.latest_version !== null && status.up_to_date === false);
  const statusTone = status.up_to_date === true ? "ok" : status.last_result?.kind === "failed" ? "danger" : installable ? "warn" : "neutral";

  return (
    <section className="tab active update-screen">
      <Panel
        title="Version"
        actions={<Pill tone={statusTone}>{status.source_install ? "Source checkout" : status.up_to_date === true ? "Up to date" : installable ? "Update available" : "Status unknown"}</Pill>}
      >
        <dl className="update-grid">
          <div><dt>Current version</dt><dd>v{status.current_version}</dd></div>
          <div><dt>Latest version</dt><dd>{status.latest_version ? `v${status.latest_version}` : status.source_install ? "Source checkout" : "Not checked"}</dd></div>
          <div><dt>Last check</dt><dd>{status.last_check_ms ? formatDate(status.last_check_ms) : "Never"}</dd></div>
          <div><dt>Next scheduled check</dt><dd>{status.next_check_at ? formatDate(status.next_check_at) : "Unavailable"}</dd></div>
        </dl>
        {status.last_result ? (
          <p className={`note update-result ${status.last_result.kind}`}>
            {status.last_result.message}
            {status.last_install_path ? <> · Install path: {status.last_install_path === "handover" ? "service handover" : "binary swap"}</> : null}
          </p>
        ) : null}
        {installable && (status.changes.length > 0 || status.compare_url) ? (
          <Disclosure title={`What changed (${status.changes.length}${status.changes_truncated ? ` + ${status.changes_truncated} more` : " commits"})`}>
            {status.changes.length > 0 ? (
              <ul className="update-changes">
                {status.changes.map((change) => (
                  <li key={change.sha}>
                    <a href={change.url} target="_blank" rel="noreferrer">{change.subject}</a>
                    <span><a className="mono" href={change.url} target="_blank" rel="noreferrer">{change.sha}</a>{change.author ? ` · ${change.author}` : ""}</span>
                  </li>
                ))}
              </ul>
            ) : <p className="dim">The commit list is unavailable.</p>}
            {status.compare_url ? <a className="text-link" href={status.compare_url} target="_blank" rel="noreferrer">Open full diff on GitHub</a> : null}
          </Disclosure>
        ) : null}
        <div className="toolbar update-actions">
          <button type="button" className="btn" disabled={status.checking || busy !== null} onClick={() => void check(false)}>
            {status.checking || busy === "check" ? "Checking…" : "Check for updates"}
          </button>
          <button type="button" className="btn primary" disabled={!installable || status.checking || busy !== null || status.readonly} onClick={() => void check(true)}>
            {busy === "install" ? "Installing…" : "Install now"}
          </button>
        </div>
      </Panel>

      <Panel title="Automatic updates" sub="Checks run on the configured schedule and install only while this switch is on">
        <Checkbox checked={status.auto_update} disabled={locked || busy !== null} onChange={(value) => void setAuto(value)} label="Install updates automatically" />
        {locked ? <p className="note">{status.readonly ? "Configuration is read-only." : "LLM_HUB_AUTO_UPDATE pins this value in the service environment."}</p> : null}
        <div className="field update-schedule-field">
          <label htmlFor="update-schedule">Check schedule</label>
          <Select id="update-schedule" value={schedule} options={options} disabled={scheduleLocked || busy !== null} onChange={(value) => {
            setSchedule(value);
            setScheduleError(null);
            if (value !== CUSTOM) {
              void saveSchedule(value);
            }
          }} />
          {schedule === CUSTOM ? (
            <div className="update-custom-schedule">
              <label className="dim" htmlFor="update-cron">Five-field cron</label>
              <input id="update-cron" className="input mono" value={customCron} placeholder="0 3 * * *" disabled={scheduleLocked || busy !== null} aria-invalid={scheduleError !== null} aria-describedby={scheduleError ? "update-schedule-error" : undefined} onChange={(event) => setCustomCron(event.target.value)} />
              <button type="button" className="btn small" disabled={scheduleLocked || busy !== null || customCron.trim() === ""} onClick={() => void saveSchedule(customCron)}>Save schedule</button>
            </div>
          ) : null}
          {scheduleError ? <p id="update-schedule-error" className="field-error" role="alert">{scheduleError}</p> : null}
          {scheduleLocked ? <p className="note">{status.readonly ? "Configuration is read-only." : "LLM_HUB_UPDATE_SCHEDULE pins this value in the service environment."}</p> : null}
        </div>
      </Panel>
    </section>
  );
}
