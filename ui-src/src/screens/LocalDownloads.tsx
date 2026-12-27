import { type FormEvent, useCallback, useEffect, useRef, useState } from "react";

import { InlineConfirm } from "../components/InlineConfirm";
import { ModelIcon } from "../components/ModelIcon";
import { NumberField } from "../components/NumberField";
import { Panel } from "../components/Panel";
import { Pill } from "../components/Pill";
import { Select } from "../components/Select";
import { api } from "../lib/api";
import { errorText, formatNumber } from "../lib/format";
import {
  defaultModelId,
  downloadRequest,
  formatBytes,
  hasRunningJob,
  hfFilesPath,
  hfSearchPath,
  jobBadge,
  jobPercent,
  LOCAL_ENV_HINT,
} from "../lib/localModels";
import type { DownloadJob, DownloadsResponse, HfFile, HfFilesResponse, HfRepo, HfSearchResponse } from "../lib/types";

const POLL_MS = 1000;
const CTX_STEP = 1024;

/** A new object per click, so the same term searches again. */
export interface SearchPrefill {
  readonly term: string;
}

interface LocalDownloadsProps {
  readonly profiles: readonly string[] | null;
  readonly prefill: SearchPrefill | null;
}

function ErrorLine({ children }: { readonly children: string }) {
  return (
    <p className="local-models-error" role="alert">
      {children}
    </p>
  );
}

function TokenForm() {
  const [token, setToken] = useState("");
  const [status, setStatus] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const save = async (event: FormEvent) => {
    event.preventDefault();
    try {
      await api("/api/local/hf/token", { method: "PUT", body: JSON.stringify({ token: token.trim() }) });
      setToken("");
      setError(null);
      setStatus("Token saved until the hub restarts.");
    } catch (err) {
      setStatus(null);
      setError(`Could not save the token: ${errorText(err)}`);
    }
  };

  return (
    <form className="local-models-row" onSubmit={(event) => void save(event)}>
      <label htmlFor="local-hf-token">Hugging Face token</label>
      <input
        id="local-hf-token"
        className="input local-models-grow"
        type="password"
        autoComplete="off"
        placeholder="For gated repositories"
        value={token}
        onChange={(event) => setToken(event.target.value)}
      />
      <button type="submit" className="btn" disabled={token.trim() === ""}>
        Save token
      </button>
      <span className="muted" aria-live="polite">
        {status}
      </span>
      {error ? <ErrorLine>{error}</ErrorLine> : null}
    </form>
  );
}

interface FilePickerProps {
  readonly repo: string;
  readonly profiles: readonly string[] | null;
  readonly onStarted: () => void;
}

function FilePicker({ repo, profiles, onStarted }: FilePickerProps) {
  const [files, setFiles] = useState<readonly HfFile[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [file, setFile] = useState("");
  const [id, setId] = useState("");
  const [ctx, setCtx] = useState("");
  const [profile, setProfile] = useState("");
  const [starting, setStarting] = useState(false);
  const target = profile || (profiles?.[0] ?? "");

  useEffect(() => {
    let stale = false;
    api<HfFilesResponse>(hfFilesPath(repo))
      .then((body) => {
        if (!stale) {
          setFiles(body.files);
        }
      })
      .catch((err: unknown) => {
        if (!stale) {
          setError(`Could not list the files: ${errorText(err)}`);
        }
      });
    return () => {
      stale = true;
    };
  }, [repo]);

  const pick = (name: string) => {
    setFile(name);
    setId(defaultModelId(name));
    setError(null);
  };

  const start = async (event: FormEvent) => {
    event.preventDefault();
    setStarting(true);
    try {
      await api("/api/local/downloads", {
        method: "POST",
        body: JSON.stringify(downloadRequest({ profile: target, repo, file, id, ctx })),
      });
      setError(null);
      onStarted();
    } catch (err) {
      setError(`Could not start the download: ${errorText(err)}`);
    }
    setStarting(false);
  };

  return (
    <div className="local-models-picker">
      <h3>
        Files in{" "}
        <span className="mono model-inline">
          <ModelIcon id={repo} />
          {repo}
        </span>
      </h3>
      {error ? <ErrorLine>{error}</ErrorLine> : null}
      {files === null && !error ? <p className="muted">Listing files…</p> : null}
      {files !== null && files.length === 0 ? <p className="muted">This repository has no GGUF file.</p> : null}
      {files !== null && files.length > 0 ? (
        <div className="table-scroll local-models-files">
          <table className="table">
            <thead>
              <tr>
                <th>File</th>
                <th>Quant</th>
                <th className="num">Size</th>
                <th />
              </tr>
            </thead>
            <tbody>
              {files.map((entry) => (
                <tr key={entry.name}>
                  <td>
                    <span className="mono model-inline">
                      <ModelIcon id={entry.name} />
                      {entry.name}
                    </span>
                    {entry.shards !== null && entry.shards > 1 ? (
                      <>
                        {" "}
                        <Pill>{entry.shards} shards</Pill>
                      </>
                    ) : null}
                  </td>
                  <td className="mono">{entry.quant ?? "unknown"}</td>
                  <td className="num">{formatBytes(entry.size_bytes)}</td>
                  <td>
                    <button
                      type="button"
                      className="btn small"
                      aria-pressed={entry.name === file}
                      aria-label={`Choose ${entry.name}`}
                      onClick={() => pick(entry.name)}
                    >
                      {entry.name === file ? "✓ Chosen" : "Choose"}
                    </button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : null}
      {file ? (
        <form className="local-models-row" onSubmit={(event) => void start(event)}>
          <label htmlFor="local-model-id">Model id</label>
          <input
            id="local-model-id"
            className="input local-models-grow"
            value={id}
            onChange={(event) => setId(event.target.value)}
          />
          <span>Context</span>
          <NumberField value={ctx} onChange={setCtx} ariaLabel="Context size (optional)" min={0} step={CTX_STEP} />
          {profiles !== null && profiles.length > 1 ? (
            <Select
              ariaLabel="Local profile"
              value={target}
              options={profiles.map((name) => ({ value: name, label: name }))}
              onChange={setProfile}
            />
          ) : null}
          <button type="submit" className="btn primary" disabled={starting || !target || id.trim() === ""}>
            {starting ? "Starting…" : "Download"}
          </button>
        </form>
      ) : null}
    </div>
  );
}

interface SearchProps {
  readonly profiles: readonly string[] | null;
  readonly prefill: SearchPrefill | null;
  readonly onStarted: () => void;
}

function HubSearch({ profiles, prefill, onStarted }: SearchProps) {
  const [term, setTerm] = useState("");
  const [seenPrefill, setSeenPrefill] = useState(prefill);
  const [repos, setRepos] = useState<readonly HfRepo[] | null>(null);
  const [repo, setRepo] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [searching, setSearching] = useState(false);
  const latest = useRef(0);
  const input = useRef<HTMLInputElement>(null);

  const search = useCallback(async (query: string) => {
    const request = ++latest.current;
    setSearching(true);
    setRepo(null);
    try {
      const body = await api<HfSearchResponse>(hfSearchPath(query));
      if (request === latest.current) {
        setRepos(body.repos);
        setError(null);
        setSearching(false);
      }
    } catch (err) {
      if (request === latest.current) {
        setRepos(null);
        setError(`Could not search Hugging Face: ${errorText(err)}`);
        setSearching(false);
      }
    }
  }, []);

  if (prefill !== seenPrefill) {
    setSeenPrefill(prefill);
    setTerm(prefill?.term ?? "");
  }

  useEffect(() => {
    if (prefill) {
      input.current?.focus();
      void search(prefill.term);
    }
  }, [prefill, search]);

  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (term.trim()) {
      void search(term.trim());
    }
  };

  return (
    <>
      <form className="local-models-row" role="search" onSubmit={submit}>
        <input
          ref={input}
          className="input local-models-grow"
          aria-label="Search GGUF models on Hugging Face"
          placeholder="Search GGUF models"
          value={term}
          onChange={(event) => setTerm(event.target.value)}
        />
        <button type="submit" className="btn" disabled={term.trim() === ""}>
          Search
        </button>
      </form>
      {error ? <ErrorLine>{error}</ErrorLine> : null}
      {searching ? <p className="muted">Searching…</p> : null}
      {!searching && repos !== null && repos.length === 0 ? <p className="muted">No GGUF repository matches.</p> : null}
      {!searching && repos !== null && repos.length > 0 ? (
        <ul className="local-models-repos">
          {repos.map((entry) => (
            <li key={entry.repo}>
              <button
                type="button"
                className="btn small"
                aria-pressed={entry.repo === repo}
                onClick={() => setRepo(entry.repo)}
              >
                <span className="mono model-inline">
                  <ModelIcon id={entry.repo} />
                  {entry.repo}
                </span>
              </button>
              {entry.gated ? <Pill tone="warn">gated</Pill> : null}
              <span className="muted">
                {formatNumber(entry.downloads ?? 0)} downloads · {formatNumber(entry.likes ?? 0)} likes
              </span>
            </li>
          ))}
        </ul>
      ) : null}
      {repo ? <FilePicker key={repo} repo={repo} profiles={profiles} onStarted={onStarted} /> : null}
    </>
  );
}

interface JobRowProps {
  readonly job: DownloadJob;
  readonly onAction: (path: string, method: "POST" | "DELETE") => void;
}

function JobRow({ job, onAction }: JobRowProps) {
  const [confirming, setConfirming] = useState(false);
  const badge = jobBadge(job.state);
  const percent = jobPercent(job);
  const path = `/api/local/downloads/${encodeURIComponent(job.id)}`;
  return (
    <li>
      <div className="local-models-row">
        <span className="mono local-models-grow model-inline">
          <ModelIcon id={job.id} />
          {job.id}
        </span>
        <Pill tone={badge.tone}>{badge.label}</Pill>
        {job.state === "running" ? (
          <button type="button" className="btn small" onClick={() => onAction(`${path}/pause`, "POST")}>
            Pause
          </button>
        ) : null}
        {job.state === "paused" || job.state === "failed" ? (
          <button type="button" className="btn small" onClick={() => onAction(`${path}/resume`, "POST")}>
            Resume
          </button>
        ) : null}
        {job.state !== "done" ? (
          <button type="button" className="btn small danger" onClick={() => setConfirming(true)}>
            Cancel
          </button>
        ) : null}
      </div>
      <div className="local-models-row">
        <progress
          className="local-models-progress local-models-grow"
          aria-label={`Download progress of ${job.id}`}
          max={100}
          value={percent ?? undefined}
        />
        <span className="muted">
          {formatBytes(job.done_bytes)} of {formatBytes(job.total_bytes)}
          {percent === null ? "" : ` (${percent}%)`}
        </span>
      </div>
      {job.error ? <ErrorLine>{job.error}</ErrorLine> : null}
      {confirming && job.state !== "done" ? (
        <InlineConfirm
          title={`Cancel the download of ${job.id}?`}
          confirmLabel="Remove download"
          onCancel={() => setConfirming(false)}
          onConfirm={() => {
            setConfirming(false);
            onAction(path, "DELETE");
          }}
        >
          The hub deletes the partial files.
        </InlineConfirm>
      ) : null}
    </li>
  );
}

export function LocalDownloads({ profiles, prefill }: LocalDownloadsProps) {
  const [jobs, setJobs] = useState<readonly DownloadJob[] | null>(null);
  const [listError, setListError] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const running = jobs !== null && hasRunningJob(jobs);

  const refresh = useCallback(async () => {
    try {
      const body = await api<DownloadsResponse>("/api/local/downloads");
      setJobs(body.jobs);
      setListError(null);
    } catch (err) {
      setListError(`Could not read /api/local/downloads: ${errorText(err)}`);
    }
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  useEffect(() => {
    if (!running) {
      return;
    }
    const timer = setInterval(() => void refresh(), POLL_MS);
    return () => clearInterval(timer);
  }, [running, refresh]);

  const act = async (path: string, method: "POST" | "DELETE") => {
    try {
      await api(path, { method });
      setActionError(null);
    } catch (err) {
      setActionError(`The action failed: ${errorText(err)}`);
    }
    await refresh();
  };

  return (
    <>
      <Panel title="Download a model" sub="GGUF files from Hugging Face">
        {profiles !== null && profiles.length === 0 ? (
          <div className="local-models-hint">
            <p>
              Downloads need a local profile. Add these lines to <code>.env</code> and restart the hub:
            </p>
            <pre>{LOCAL_ENV_HINT}</pre>
          </div>
        ) : null}
        <TokenForm />
        <HubSearch profiles={profiles} prefill={prefill} onStarted={() => void refresh()} />
      </Panel>
      <Panel title="Downloads">
        {listError ? <ErrorLine>{listError}</ErrorLine> : null}
        {actionError ? <ErrorLine>{actionError}</ErrorLine> : null}
        {jobs === null && !listError ? <p className="muted">Reading downloads…</p> : null}
        {jobs !== null && jobs.length === 0 ? <p className="muted">No downloads yet.</p> : null}
        {jobs !== null && jobs.length > 0 ? (
          <ul className="local-models-jobs">
            {jobs.map((job) => (
              <JobRow key={job.id} job={job} onAction={(path, method) => void act(path, method)} />
            ))}
          </ul>
        ) : null}
      </Panel>
    </>
  );
}
