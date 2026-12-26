import { type FormEvent, type ReactNode, useState } from "react";

import type { SmartAutoBaseRole, SmartAutoRole } from "../lib/types";
import { Select, type SelectOption } from "./Select";

const BASE_ROLES: readonly SmartAutoBaseRole[] = [
  "planning",
  "investigation",
  "implementation",
  "validation",
  "conversation",
];
const BASE_OPTIONS: readonly SelectOption[] = BASE_ROLES.map((role) => ({ value: role, label: role }));
const FILTER_OPTIONS: readonly SelectOption[] = [
  { value: "default", label: "Profile filters: default" },
  { value: "on", label: "Profile filters: on" },
  { value: "off", label: "Profile filters: off" },
];
const NAME_PATTERN = /^[A-Za-z0-9_-]{1,64}$/;

function builtin(name: string): SmartAutoBaseRole | undefined {
  return BASE_ROLES.find((role) => role === name.toLowerCase());
}

function emptyRole(name: string): SmartAutoRole {
  return { name, base: builtin(name) ?? "implementation", cues: [], include: [], exclude: [], allow: [] };
}

/** `name-copy`, then `name-2`, `name-3` and so on until no listed role uses it. */
function freeName(roles: readonly SmartAutoRole[], name: string): string {
  const taken = new Set(roles.map((role) => role.name.toLowerCase()));
  const stem = name.slice(0, 59);
  let candidate = `${stem}-copy`;
  for (let index = 2; taken.has(candidate.toLowerCase()); index += 1) {
    candidate = `${stem}-${index}`;
  }
  return candidate;
}

function filterValue(flag: boolean | undefined): string {
  if (flag === undefined) {
    return "default";
  }
  return flag ? "on" : "off";
}

interface SmartAutoRolesEditorProps {
  readonly roles: readonly SmartAutoRole[];
  readonly disabled: boolean;
  readonly renderGlobs: (
    label: string,
    globs: readonly string[],
    onChange: (globs: readonly string[]) => void,
    placeholder?: string,
  ) => ReactNode;
  readonly onChange: (roles: readonly SmartAutoRole[]) => void;
}

/** Adds, duplicates, edits and deletes the rules roles. The caller saves them with the other rules. */
export function SmartAutoRolesEditor({ roles, disabled, renderGlobs, onChange }: SmartAutoRolesEditorProps) {
  const [name, setName] = useState("");
  const [source, setSource] = useState("implementation");
  const [error, setError] = useState<string | null>(null);

  const replace = (index: number, next: SmartAutoRole) => {
    onChange(roles.map((role, at) => (at === index ? next : role)));
  };

  const add = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const next = name.trim();
    if (!NAME_PATTERN.test(next)) {
      setError("Use 1 to 64 letters, digits, - or _.");
      return;
    }
    if (roles.some((role) => role.name.toLowerCase() === next.toLowerCase())) {
      setError(`${next} is already a role.`);
      return;
    }
    onChange([...roles, emptyRole(next)]);
    setName("");
    setError(null);
  };

  const sources = [...new Set([...BASE_ROLES, ...roles.map((role) => role.name)])];
  const selected = sources.includes(source) ? source : "implementation";

  const duplicate = () => {
    const found = roles.find((role) => role.name === selected) ?? emptyRole(selected);
    onChange([...roles, { ...found, name: freeName(roles, found.name) }]);
  };

  return (
    <div className="smart-auto-roles">
      <h3 className="smart-auto-rules-heading">Roles</h3>
      <p className="dim smart-auto-rules-hint">
        A role scores as its base role, and its lists add to the global rules. A built-in role name changes that role.
      </p>
      <form className="smart-auto-rules-form" onSubmit={add}>
        <label className="smart-auto-filter">
          <span>Role name</span>
          <input
            className="input"
            value={name}
            placeholder="docs-writer"
            disabled={disabled}
            onChange={(event) => {
              setName(event.target.value);
              setError(null);
            }}
          />
        </label>
        <button type="submit" className="btn small" disabled={disabled || name.trim() === ""}>
          Add role
        </button>
        <Select
          ariaLabel="Role to duplicate"
          value={selected}
          options={sources.map((role) => ({ value: role, label: role }))}
          disabled={disabled}
          onChange={setSource}
        />
        <button type="button" className="btn small" disabled={disabled} onClick={duplicate}>
          Duplicate role
        </button>
      </form>
      {error !== null ? (
        <p className="smart-auto-rules-error" role="alert">
          {error}
        </p>
      ) : null}

      {roles.map((role, index) => {
        const label = role.name || `role ${index + 1}`;
        return (
          // A rename keeps the key, so the input keeps focus; an add or delete resets the add-glob fields.
          <div key={`${roles.length}-${index}`} className="smart-auto-rules-group">
            <div className="smart-auto-role-head">
              <label className="smart-auto-filter">
                <span>Name</span>
                <input
                  className="input"
                  value={role.name}
                  disabled={disabled}
                  onChange={(event) => {
                    const next = event.target.value;
                    replace(index, { ...role, name: next, base: builtin(next) ?? role.base });
                  }}
                />
              </label>
              <Select
                ariaLabel={`${label} base role`}
                value={role.base}
                options={BASE_OPTIONS}
                disabled={disabled || builtin(role.name) !== undefined}
                onChange={(value) => replace(index, { ...role, base: builtin(value) ?? role.base })}
              />
              <Select
                ariaLabel={`${label} profile filters`}
                value={filterValue(role.use_profile_filters)}
                options={FILTER_OPTIONS}
                disabled={disabled}
                onChange={(value) =>
                  replace(index, { ...role, use_profile_filters: value === "default" ? undefined : value === "on" })
                }
              />
              <button
                type="button"
                className="btn small danger"
                aria-label={`Delete ${label}`}
                disabled={disabled}
                onClick={() => onChange(roles.filter((_, at) => at !== index))}
              >
                Delete
              </button>
            </div>
            <span className="dim">Cue words</span>
            {renderGlobs(`${label} cues`, role.cues, (cues) => replace(index, { ...role, cues }), "release notes")}
            <span className="dim">Include</span>
            {renderGlobs(`${label} include`, role.include, (include) => replace(index, { ...role, include }))}
            <span className="dim">Exclude</span>
            {renderGlobs(`${label} exclude`, role.exclude, (exclude) => replace(index, { ...role, exclude }))}
            <span className="dim">Allow</span>
            {renderGlobs(`${label} allow`, role.allow, (allow) => replace(index, { ...role, allow }))}
          </div>
        );
      })}
    </div>
  );
}
