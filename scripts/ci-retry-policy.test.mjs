import assert from "node:assert/strict";
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { backoffSeconds, decide, main } from "./ci-retry-policy.mjs";

process.env.HARNESS_ORCH_HOME = mkdtempSync(join(tmpdir(), "orch-"));
const run = (o = {}) => ({ id: 1, attempt: 1, sha: "a", status: "completed", conclusion: "failure", name: "pr", sameRepo: true, ...o });
const job = (name, conclusion, notes = []) => ({ name, conclusion, notes, failedSteps: 0 });
const d = (o) => decide({ run: run(o.run), latestSha: "a", currentAttempt: 1, jobs: o.jobs, ...o.extra });
const QUEUE = "The job was not acquired by Runner of type hosted even after multiple attempts";

test("runner acquisition annotation retries, aggregate gate ignored", () => {
  const r = d({ jobs: [job("test", "cancelled", [QUEUE]), job("pr-ok", "failure")] });
  assert.equal(r.retry, true);
  assert.equal(r.delaySec, 60);
});
test("registry outage retries for every watched workflow", () => {
  for (const name of ["release", "pr", "pr-binary", "size"])
    assert.equal(d({ run: { name }, jobs: [job("b", "failure", ["error from registry: Data limit exceeded"])] }).retry, true);
});
test("manual cancel, unknown and real failures do not retry", () => {
  assert.equal(d({ run: { conclusion: "cancelled" }, jobs: [job("t", "cancelled")] }).retry, false);
  assert.equal(d({ jobs: [job("t", "failure", ["Process completed with exit code 101"])] }).retry, false);
  assert.equal(d({ jobs: [job("pr-ok", "failure")] }).retry, false);
});
test("mixed deterministic and transient does not retry", () => {
  assert.equal(d({ jobs: [job("a", "cancelled", [QUEUE]), job("coverage", "failure", ["slow test"])] }).retry, false);
});
test("stale SHA, stale attempt, fork, unwatched and 5th attempt do not retry", () => {
  const jobs = [job("a", "cancelled", [QUEUE])];
  assert.equal(d({ jobs, extra: { latestSha: "b" } }).retry, false);
  assert.equal(d({ jobs, extra: { currentAttempt: 2 } }).retry, false);
  assert.equal(d({ jobs, run: { sameRepo: false } }).retry, false);
  assert.equal(d({ jobs, run: { name: "other" } }).retry, false);
  assert.equal(d({ jobs, run: { attempt: 5 }, extra: { currentAttempt: 5 } }).retry, false);
  assert.equal(d({ jobs, run: { attempt: 4 }, extra: { currentAttempt: 4 } }).retry, true);
});
test("backoff doubles and caps", () => {
  assert.deepEqual([1, 2, 3, 4, 5].map(backoffSeconds), [60, 120, 240, 480, 900]);
});

test("nested aggregate, generic registry text and queue messages are not proof", () => {
  assert.equal(d({ jobs: [job("test / pr-ok", "failure")] }).reason, "only an aggregate gate failed");
  assert.equal(d({ jobs: [job("b", "failure", ["error from registry: denied"])] }).retry, false);
  assert.equal(d({ jobs: [job("b", "failure", ["unexpected status 500 from tool"])] }).retry, false);
  assert.equal(d({ jobs: [job("b", "cancelled", ["Waiting for a runner to pick up this job"])] }).retry, false);
  assert.equal(d({ jobs: [job("b", "failure", ["ghcr.io push: unexpected status 503"])] }).retry, true);
});
test("mixed cancellation: transient plus manual cancel does not retry", () => {
  assert.equal(d({ jobs: [job("a", "cancelled", [QUEUE]), job("b", "cancelled")] }).retry, false);
});

test("assertion text with a network keyword is deterministic and never retried", () => {
  for (const n of ["assertion failed: expected ETIMEDOUT got ok", "panicked at 'got 503 Service Unavailable'",
    "test proxy::retry ... FAILED: could not resolve host", "AssertionError: ECONNRESET"])
    assert.equal(d({ jobs: [job("t", "failure", [n, "Process completed with exit code 101."])] }).retry, false, n);
  assert.equal(d({ jobs: [job("t", "failure", ["ECONNRESET", "Process completed with exit code 1."])] }).retry, true);
  assert.equal(d({ jobs: [job("t", "failure", [QUEUE, "assertion failed: x"])] }).retry, false);
});

const mock = (o = {}) => {
  const calls = [];
  const run = { id: 9, run_attempt: 1, head_sha: "a", status: "completed", conclusion: "failure", name: "pr", event: "pull_request",
    head_repository: { full_name: "o/r" }, pull_requests: [{ number: 3 }], ...o.run };
  const api = (p) => {
    calls.push(p);
    if (p.endsWith("/actions/runs/9")) return run;
    if (p.includes("/pulls/")) return { state: "open", head: { sha: "a" }, ...o.pull };
    if (p.includes("/jobs")) return { jobs: o.jobs ?? [{ name: "test / build", conclusion: "cancelled", id: 1, check_run_url: "https://x/check-runs/77" },
      { name: "test / pr-ok", conclusion: "failure", id: 2, check_run_url: "https://x/check-runs/78" }] };
    if (p.includes("/annotations")) return [{ message: o.note ?? QUEUE }];
    throw new Error(p);
  };
  const reruns = [];
  const io = { api, rerun: (id) => reruns.push(id), sleep: async () => {}, log: () => {} };
  return { calls, reruns, io };
};
const env = { GH_REPO: "o/r", RUN_ID: "9" };
test("main skips a successful run before any other API call", async () => {
  const m = mock({ run: { conclusion: "success" } });
  await main(env, m.io);
  assert.equal(m.calls.length, 1);
});
test("main reruns once, reads annotations by check_run_url id", async () => {
  const m = mock();
  await main(env, m.io);
  assert.deepEqual(m.reruns, [ "9" ]);
  assert.ok(m.calls.includes("repos/o/r/check-runs/77/annotations"));
  assert.ok(!m.calls.some((c) => c.includes("/check-runs/78/")));
});
test("main skips a closed PR and a manual cancel", async () => {
  const a = mock({ pull: { state: "closed" } });
  await main(env, a.io);
  assert.deepEqual(a.reruns, []);
  const b = mock({ note: "The run was canceled by @user" });
  await main(env, b.io);
  assert.deepEqual(b.reruns, []);
});
test("main skips when the PR closes or attempt changes during backoff", async () => {
  const m = mock();
  let n = 0;
  m.io.sleep = async () => { n++; };
  const base = m.io.api;
  let pulls = 0;
  m.io.api = (p) => (p.includes("/pulls/") && ++pulls > 1 ? { state: "closed", head: { sha: "a" } } : base(p));
  await main(env, m.io);
  assert.equal(n, 1);
  assert.deepEqual(m.reruns, []);
});
