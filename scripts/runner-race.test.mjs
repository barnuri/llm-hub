import assert from "node:assert/strict";
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { spawnSync } from "node:child_process";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

const dir = new URL("../.github/actions/runner-race/", import.meta.url).pathname;
const yml = readFileSync(join(dir, "action.yml"), "utf8");
// The step body of the real action, run as the composite step runs it.
const body = yml.split("run: |\n")[1].split("\n").map((l) => l.replace(/^ {8}/, "")).join("\n");
const ASSET = "llm-hub-macos-aarch64";

// jobs: [name, status, conclusion]. Returns { code, out, outputs } for the action with the given mode and groups input.
function race(jobs, mode, groups) {
  const tmp = mkdtempSync(join(tmpdir(), "race-"));
  try {
    const tsv = jobs.map((j) => j.join("\t")).join("\n");
    writeFileSync(join(tmp, "jobs.tsv"), tsv + "\n");
    writeFileSync(join(tmp, "gh"), `#!/bin/sh\ncat "${tmp}/jobs.tsv"\n`);
    chmodSync(join(tmp, "gh"), 0o755);
    // Mock sleep: the script polls again only after a sleep, so exit 77 marks "still pending" and ends the loop.
    writeFileSync(join(tmp, "sleep"), "#!/bin/sh\nexit 77\n");
    chmodSync(join(tmp, "sleep"), 0o755);
    writeFileSync(join(tmp, "step.sh"), body);
    const output = join(tmp, "out");
    writeFileSync(output, "");
    const r = spawnSync("bash", [join(tmp, "step.sh")], {
      encoding: "utf8",
      timeout: 10000,
      env: {
        PATH: `${tmp}:${process.env.PATH}`,
        HOME: tmp,
        HARNESS_ORCH_HOME: join(tmp, "orch"),
        GITHUB_REPOSITORY: "o/r",
        GITHUB_RUN_ID: "1",
        GITHUB_OUTPUT: output,
        MODE: mode,
        GROUPS_INPUT: groups,
        SCRIPT: join(dir, "runner-race.sh"),
        RUNNER_RACE_POLL_S: "0.05",
      },
    });
    assert.equal(r.error, undefined, "step must not time out");
    return { code: r.status, out: r.stdout + r.stderr, outputs: readFileSync(output, "utf8") };
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
}
const j = (name, status, conclusion = "-") => [name, status, conclusion];
const group = `build ${ASSET}`;

test("wait-exact passes when macOS won and Windows is queued", () => {
  const r = race([j(`${group} (macos-14)`, "completed", "success"), j("build llm-hub-windows-x86_64.exe (windows-latest)", "queued")], "wait-exact", group);
  assert.equal(r.code, 0, r.out);
});

test("wait-exact passes when macOS won and Windows failed", () => {
  const r = race([j(`${group} (macos-14)`, "completed", "success"), j("build llm-hub-windows-x86_64.exe (windows-latest)", "completed", "failure")], "wait-exact", group);
  assert.equal(r.code, 0, r.out);
});

test("wait-exact passes with a duplicate pool where one runner won", () => {
  const r = race([j(`${group} (macos-14)`, "completed", "failure"), j(`${group} (macos-15)`, "completed", "success")], "wait-exact", group);
  assert.equal(r.code, 0, r.out);
});

test("wait-exact fails when every runner of the exact group failed", () => {
  const r = race([j(`${group} (macos-14)`, "completed", "failure"), j(`${group} (macos-15)`, "completed", "failure")], "wait-exact", group);
  assert.equal(r.code, 1, r.out);
  assert.match(r.out, /failed on every runner/);
});

test("wait-exact keeps waiting while the group is pending", () => {
  const r = race([j(`${group} (macos-14)`, "in_progress")], "wait-exact", group);
  assert.equal(r.code, 77, r.out);
});

test("wait-exact does not match a group by prefix", () => {
  const r = race([j(`${group}-extra (macos-14)`, "completed", "success")], "wait-exact", group);
  assert.equal(r.code, 77, r.out);
});

test("the old wait mode splits on spaces and never matches", () => {
  const r = race([j(`${group} (macos-14)`, "completed", "success")], "wait", group);
  assert.equal(r.code, 77, r.out);
});

test("state mode still reports won", () => {
  const r = race([j(`${group} (macos-14)`, "completed", "success")], "state", group);
  assert.equal(r.code, 0, r.out);
  assert.match(r.outputs, /state=won/);
});

test("release publish job uses wait-exact", () => {
  const rel = readFileSync(new URL("../.github/workflows/release.yml", import.meta.url), "utf8");
  assert.match(rel, /mode: wait-exact\n\s+groups: build \$\{\{ matrix\.asset \}\}/);
});

test("release builds use the Intel pool only as a macOS fallback", () => {
  const rel = readFileSync(new URL("../.github/workflows/release.yml", import.meta.url), "utf8");
  const primary = rel.slice(rel.indexOf("\n  build:"), rel.indexOf("\n  plan-fallback:"));
  assert.doesNotMatch(primary, /macos-15-intel/);
  assert.match(rel, /name: build \$\{\{ matrix\.asset \}\} \(macos-15-intel\)/);
  assert.match(rel, /if: needs\.plan-fallback\.outputs\.matrix != '\[\]'/);
});

// Runs the real --jq filter on API-shaped jobs, so start mode and the yield marker are covered end to end.
function apiRace(jobs, mode, groups) {
  const tmp = mkdtempSync(join(tmpdir(), "race-api-"));
  try {
    writeFileSync(join(tmp, "jobs.json"), JSON.stringify({ jobs }));
    writeFileSync(join(tmp, "gh"), `#!/bin/sh\nfor last; do :; done\njq -r "$last" "${tmp}/jobs.json"\n`);
    chmodSync(join(tmp, "gh"), 0o755);
    const r = spawnSync("sh", [join(dir, "runner-race.sh"), mode, groups], {
      encoding: "utf8",
      timeout: 10000,
      env: { PATH: `${tmp}:${process.env.PATH}`, GITHUB_REPOSITORY: "o/r", GITHUB_RUN_ID: "1" },
    });
    assert.equal(r.status, 0, r.stderr);
    return r.stdout.trim();
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
}
const arm = "test-macos (macos-latest)";
const intel = "test-macos (macos-15-intel)";
function job(name, id, second, conclusion = null, yielded = false) {
  const steps = second === null ? [] : [{ name: "Set up job", started_at: `2026-01-01T00:00:0${second}Z`, conclusion: "success" }];
  if (yielded) steps.push({ name: "Yield to the first runner", conclusion: "success" });
  const status = conclusion ? "completed" : second === null ? "queued" : "in_progress";
  return { name: `test / ${name}`, id, status, conclusion, steps };
}

test("start mode: the first runner runs and the later one yields", () => {
  const jobs = [job(arm, 1, 1), job(intel, 2, 5)];
  assert.equal(apiRace(jobs, "start", arm), "run");
  assert.equal(apiRace(jobs, "start", intel), "yield");
});

test("start mode: the lower job id wins a tie", () => {
  const jobs = [job(arm, 1, 1), job(intel, 2, 1)];
  assert.equal(apiRace(jobs, "start", arm), "run");
  assert.equal(apiRace(jobs, "start", intel), "yield");
});

test("start mode: runs when the other runner is queued, failed or yielded", () => {
  for (const other of [job(intel, 2, null), job(intel, 2, 0, "failure"), job(intel, 2, 0, "success", true)]) {
    assert.equal(apiRace([job(arm, 1, 1), other], "start", arm), "run");
  }
});

test("start mode: yields to a success and ignores other groups", () => {
  assert.equal(apiRace([job(arm, 1, 5), job(intel, 2, 1, "success")], "start", arm), "yield");
  assert.equal(apiRace([job(arm, 1, 5), job("test-windows (windows-latest)", 2, 1)], "start", arm), "run");
});

test("a yielded job never counts as a pass", () => {
  const yielded = job(intel, 2, 5, "success", true);
  assert.equal(apiRace([job(arm, 1, 1), yielded], "state", "test-macos"), "pending");
  assert.equal(apiRace([job(arm, 1, 1, "failure"), yielded], "state", "test-macos"), "lost");
  assert.equal(apiRace([job(arm, 1, 1, "success"), yielded], "state", "test-macos"), "won");
});

test("the PR test job yields through the marker step", () => {
  const pr = readFileSync(new URL("../.github/workflows/pr.yml", import.meta.url), "utf8");
  assert.match(pr, /mode: start\n\s+groups: test-\$\{\{ matrix\.os \}\} \(\$\{\{ matrix\.runner \}\}\)/);
  assert.match(pr, /name: Yield to the first runner\n\s+if: steps\.race\.outputs\.state == 'yield'/);
});
