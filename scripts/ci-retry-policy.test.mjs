import assert from "node:assert/strict";
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { backoffSeconds, decide } from "./ci-retry-policy.mjs";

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
