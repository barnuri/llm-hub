// Offline retry policy for failed CI runs. Pure functions; `main` does the GitHub calls through `gh`.
import { execFileSync } from "node:child_process";
import { pathToFileURL } from "node:url";

export const MAX_ATTEMPTS = 5;
export const WATCHED = ["release", "pr", "pr-binary", "size"];
// Gates that only fail because a job they need failed. Never retried for their own sake.
export const AGGREGATE_JOBS = ["pr-ok"];
// A nested reusable-workflow job is named "<caller> / <job>", so match the last segment.
export const isAggregate = (name) => AGGREGATE_JOBS.includes(String(name).split(" / ").pop().trim());

const RUNNER = [
  /not acquired by runner/i,
  /runner .*(lost communication|received a shutdown signal)/i,
  /hosted runner encountered an error/i,
];
const NETWORK = [
  /data limit exceeded/i,
  /toomanyrequests/i,
  /error from registry:.*(data limit exceeded|toomanyrequests|too many requests)/i,
  /(registry|ghcr\.io|docker\.io).*unexpected status.*\b5\d\d\b/i,
  /\b(econnreset|etimedout|enotfound|eai_again)\b/i,
  /(registry|ghcr\.io|docker\.io|crates\.io|index\.crates\.io|npmjs).*(unavailable|timed out|503|502|504)/i,
  /(502|503|504) (bad gateway|service unavailable|gateway timeout)/i,
  /could not resolve host/i,
  /tls handshake timeout/i,
];

// Test, assertion and compiler output: a deterministic failure, even when it quotes a network word.
const DETERMINISTIC = [
  /assert/i, /panicked/i, /\bexpected\b/i, /\btest\b.*\bfail/i, /\bfailed\b.*\btest/i,
  /\bFAILED\b/, /error(\[E\d+\]|: could not compile)/i, /\bnot ok\b/i, /AssertionError/i,
];
const isDeterministic = (n) => DETERMINISTIC.some((re) => re.test(n));
// Companion text GitHub adds to any failed step.
const GENERIC = /^process completed with exit code \d+\.?$/i;

export const backoffSeconds = (attempt) => Math.min(60 * 2 ** (attempt - 1), 900);
const matches = (list, notes) => notes.some((n) => list.some((re) => re.test(n)));
const bad = (j) => j.conclusion === "failure" || j.conclusion === "cancelled" || j.conclusion === "timed_out";

/** Positive transient evidence for one job, from its check-run annotation messages. */
export function jobEvidence(job, notes) {
  // Mixed evidence: any assertion or compiler text in the job vetoes the retry.
  if (notes.some(isDeterministic)) return null;
  // Only a note that is not generic and is itself infra text counts, so one proof per job.
  const own = notes.filter((n) => !GENERIC.test(n.trim()));
  if (matches(RUNNER, own)) return "runner-acquisition";
  if (matches(NETWORK, own)) return "network-or-registry";
  return null;
}

/**
 * run: {id, attempt, sha, status, conclusion, name, sameRepo}; latestSha: current head of the branch/PR;
 * currentAttempt: attempt number read again now; jobs: [{name, conclusion, notes: string[], failedSteps: number}]
 * Returns {retry, reason, delaySec}.
 */
export function decide({ run, latestSha, currentAttempt, jobs, max = MAX_ATTEMPTS }) {
  const no = (reason) => ({ retry: false, reason, delaySec: 0 });
  if (!WATCHED.includes(run.name)) return no("workflow not watched");
  if (run.status !== "completed") return no("run not completed");
  if (!["failure", "cancelled", "timed_out"].includes(run.conclusion)) return no("nothing to retry");
  if (!run.sameRepo) return no("run from a fork");
  if (currentAttempt !== run.attempt) return no("stale attempt: a newer attempt exists");
  if (run.sha !== latestSha) return no("not the latest SHA");
  if (run.attempt >= max) return no(`${max} attempts used`);
  const failed = jobs.filter(bad);
  if (!failed.length) return no("no failed job");
  const real = failed.filter((j) => !isAggregate(j.name));
  if (!real.length) return no("only an aggregate gate failed");
  for (const j of real) {
    const ev = jobEvidence(j, j.notes ?? []);
    if (!ev) return no(`job "${j.name}": no positive transient evidence (deterministic, manual cancel or unknown)`);
  }
  return { retry: true, reason: `transient: ${real.map((j) => j.name).join(", ")}`, delaySec: backoffSeconds(run.attempt) };
}

const gh = (...args) => execFileSync("gh", args, { encoding: "utf8" });
const realApi = (path) => JSON.parse(gh("api", path));
const sleepMs = (ms) => new Promise((res) => setTimeout(res, ms));
const checkRunId = (j) => String(j.check_run_url ?? "").split("/").pop() || String(j.id);

/** Open-PR head SHA, or null when the PR is not open. */
const prHead = (api, repo, pr) => {
  const p = api(`repos/${repo}/pulls/${pr}`);
  return p.state === "open" ? p.head.sha : null;
};

export async function main(env, io = {}) {
  const api = io.api ?? realApi;
  const rerun = io.rerun ?? ((id) => gh("run", "rerun", String(id), "--failed"));
  const sleep = io.sleep ?? sleepMs;
  const log = io.log ?? console.log;
  const repo = env.GH_REPO;
  const runId = env.RUN_ID;
  const load = () => api(`repos/${repo}/actions/runs/${runId}`);
  const r = load();
  if (r.status === "completed" && r.conclusion === "success") return log(`run ${r.id}: success, skip`);
  const run = { id: r.id, attempt: r.run_attempt, sha: r.head_sha, status: r.status, conclusion: r.conclusion, name: r.name,
    sameRepo: r.head_repository?.full_name === repo };
  const pr = r.pull_requests?.[0]?.number;
  const head = () => {
    if (pr) return prHead(api, repo, pr);
    if (r.event === "pull_request") return null; // fork or unknown PR: never retried
    return api(`repos/${repo}/commits/${encodeURIComponent(r.head_branch)}`).sha;
  };
  const latestSha = head();
  const list = api(`repos/${repo}/actions/runs/${runId}/attempts/${r.run_attempt}/jobs?per_page=100`).jobs;
  const jobs = list.map((j) => ({ name: j.name, conclusion: j.conclusion, id: checkRunId(j),
    failedSteps: (j.steps ?? []).filter((s) => s.conclusion === "failure").length, notes: [] }));
  for (const j of jobs.filter(bad)) {
    if (isAggregate(j.name)) continue;
    j.notes = api(`repos/${repo}/check-runs/${j.id}/annotations`).map((a) => a.message ?? "");
  }
  const d = decide({ run, latestSha, currentAttempt: load().run_attempt, jobs });
  log(`run ${run.id} attempt ${run.attempt}: ${d.retry ? "RETRY" : "skip"} - ${d.reason}`);
  if (!d.retry) return;
  log(`backoff ${d.delaySec}s`);
  await sleep(d.delaySec * 1000);
  const again = load();
  if (again.run_attempt !== run.attempt) return log("attempt changed during backoff, skip");
  if (again.status !== "completed" || again.conclusion === "success") return log("run status changed during backoff, skip");
  if (head() !== run.sha) return log("SHA no longer latest or PR not open during backoff, skip");
  rerun(runId);
  log("failed jobs re-run started");
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) await main(process.env);
