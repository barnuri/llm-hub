import { type FormEvent, useCallback, useEffect, useState } from "react";

import { DataTable } from "../components/DataTable";
import { InlineConfirm } from "../components/InlineConfirm";
import { Panel } from "../components/Panel";
import { Pill } from "../components/Pill";
import { Select, type SelectOption } from "../components/Select";
import { api } from "../lib/api";
import { aliasNameProblem } from "../lib/aliases";
import { formatDate } from "../lib/format";
import type { AliasRow, AliasesResponse } from "../lib/types";
import "../styles/screens/aliases.css";

const PERSISTENT_ENV = "LLM_HUB_PERSISTENT=true";

interface AliasesScreenProps {
  /** Served model ids that an alias may target. */
  readonly models: readonly string[];
  readonly persistent: boolean;
  readonly onToast: (message: string, isError?: boolean) => void;
}

interface AliasesTableProps {
  readonly aliases: readonly AliasRow[];
  readonly onEdit: (alias: AliasRow) => void;
  readonly onDelete: (name: string) => void;
}

/** The alias table, split from the screen so a render test can mount it without hooks. */
export function AliasesTable({ aliases, onEdit, onDelete }: AliasesTableProps) {
  const rows = aliases.map((alias) => ({
    key: alias.name,
    cells: [
      { content: <span className="mono">{alias.name}</span> },
      { content: <span className="mono dim">{alias.target}</span> },
      { content: <span className="mono nowrap">{formatDate(alias.updated_ms)}</span> },
      {
        content: (
          <div className="aliases-actions">
            <button
              type="button"
              className="btn small"
              aria-label={`Edit alias ${alias.name}`}
              onClick={() => onEdit(alias)}
            >
              Edit
            </button>
            <button
              type="button"
              className="btn small danger"
              aria-label={`Delete alias ${alias.name}`}
              onClick={() => onDelete(alias.name)}
            >
              Delete
            </button>
          </div>
        ),
        className: "aliases-actions-cell",
      },
    ],
  }));
  return (
    <DataTable
      columns={[{ label: "Alias" }, { label: "Target" }, { label: "Updated" }, { label: "Actions" }]}
      rows={rows}
      empty="No model aliases yet."
      wrapClassName="aliases-scroll"
      tableClassName="aliases-table"
    />
  );
}

interface AliasesLoadErrorProps {
  readonly message: string;
  readonly onRetry: () => void;
}

/** The load failure, split from the screen so a render test can mount it without hooks. */
export function AliasesLoadError({ message, onRetry }: AliasesLoadErrorProps) {
  return (
    <Panel title="Model aliases">
      <div className="aliases-error" role="alert">
        <p className="note">{message}</p>
        <button type="button" className="btn small" onClick={onRetry}>
          Retry
        </button>
      </div>
    </Panel>
  );
}

export function AliasesScreen({ models, persistent, onToast }: AliasesScreenProps) {
  const [data, setData] = useState<AliasesResponse | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [name, setName] = useState("");
  const [target, setTarget] = useState("");
  const [editing, setEditing] = useState<string | null>(null);
  const [nameError, setNameError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [deleting, setDeleting] = useState<string | null>(null);

  const load = useCallback(() => {
    setError(null);
    api<AliasesResponse>("/api/aliases")
      .then(setData)
      .catch((err: unknown) => setError(err instanceof Error ? err.message : String(err)));
  }, []);

  useEffect(load, [load]);

  const options: readonly SelectOption[] = models.map((id) => ({
    value: id,
    label: id,
    modelId: id,
  }));
  const aliases = data?.aliases ?? [];
  const active = data?.persistent ?? persistent;

  const resetForm = () => {
    setName("");
    setTarget("");
    setEditing(null);
    setNameError(null);
  };

  const edit = (alias: AliasRow) => {
    setEditing(alias.name);
    setName(alias.name);
    setTarget(alias.target);
    setNameError(null);
  };

  const save = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const aliasName = name.trim();
    if (editing === null) {
      const problem = aliasNameProblem(aliasName);
      if (problem) {
        setNameError(problem);
        return;
      }
    }
    if (target === "") {
      onToast("Choose a target model.", true);
      return;
    }
    setSaving(true);
    try {
      if (editing === null) {
        await api<AliasRow>("/api/aliases", {
          method: "POST",
          body: JSON.stringify({ name: aliasName, target }),
        });
        onToast(`Alias ${aliasName} added`);
      } else {
        await api<AliasRow>(`/api/aliases/${encodeURIComponent(editing)}`, {
          method: "PUT",
          body: JSON.stringify({ target }),
        });
        onToast(`Alias ${editing} updated`);
      }
      resetForm();
      load();
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), true);
    } finally {
      setSaving(false);
    }
  };

  const remove = async (aliasName: string) => {
    try {
      await api<{ ok: boolean }>(`/api/aliases/${encodeURIComponent(aliasName)}`, { method: "DELETE" });
      onToast(`Alias ${aliasName} deleted`);
      if (editing === aliasName) {
        resetForm();
      }
      setDeleting(null);
      load();
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), true);
    }
  };

  if (error !== null) {
    return (
      <section className="tab active aliases">
        <AliasesLoadError message={error} onRetry={load} />
      </section>
    );
  }

  return (
    <section className="tab active aliases">
      <Panel
        title="Model aliases"
        sub={data ? `${aliases.length} ${aliases.length === 1 ? "alias" : "aliases"}` : undefined}
        actions={
          active ? undefined : (
            <Pill tone="warn" dot>
              Persistence off
            </Pill>
          )
        }
      >
        {active ? null : (
          <p className="note aliases-note">
            Set <code>{PERSISTENT_ENV}</code> to manage model aliases.
          </p>
        )}
        <form className="toolbar aliases-create" onSubmit={save} noValidate>
          <div className="aliases-create-field">
            <label className="dim" htmlFor="f-alias-name">
              Alias
            </label>
            <input
              id="f-alias-name"
              className="input"
              placeholder="opus"
              value={name}
              disabled={!active || editing !== null}
              aria-invalid={nameError !== null}
              aria-describedby={nameError ? "f-alias-name-error" : undefined}
              onChange={(event) => {
                setName(event.target.value);
                setNameError(null);
              }}
            />
            {nameError ? (
              <p id="f-alias-name-error" className="field-error" role="alert">
                {nameError}
              </p>
            ) : null}
          </div>
          <div className="aliases-create-field">
            <span className="dim">Target model</span>
            <Select
              value={target}
              options={options}
              onChange={setTarget}
              placeholder={models.length === 0 ? "No served models" : "Choose a model"}
              ariaLabel="Target model"
              disabled={!active || models.length === 0}
              className="aliases-target"
            />
          </div>
          <button type="submit" className="btn primary" disabled={!active || saving || target === ""}>
            {editing === null ? (saving ? "Adding…" : "Add alias") : saving ? "Saving…" : "Save alias"}
          </button>
          {editing === null ? null : (
            <button type="button" className="btn small" onClick={resetForm}>
              Cancel
            </button>
          )}
        </form>
        {data === null ? (
          <div className="skeleton aliases-skeleton" aria-label="Loading aliases" />
        ) : (
          <AliasesTable aliases={aliases} onEdit={edit} onDelete={setDeleting} />
        )}
      </Panel>

      {deleting ? (
        <InlineConfirm
          key={deleting}
          title={
            <>
              Delete alias <span className="mono">{deleting}</span>?
            </>
          }
          confirmLabel="Delete alias"
          onConfirm={() => void remove(deleting)}
          onCancel={() => setDeleting(null)}
        >
          Requests that still send <span className="mono">{deleting}</span> fail with 400.
        </InlineConfirm>
      ) : null}
    </section>
  );
}
