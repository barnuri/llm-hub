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
