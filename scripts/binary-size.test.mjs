import assert from "node:assert/strict";
import { chmodSync, mkdtempSync, writeFileSync } from "node:fs";
import { spawnSync } from "node:child_process";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

const script = new URL("./binary-size.sh", import.meta.url).pathname;
const ASSET = { "Linux-x86_64": "llm-hub-linux-x86_64", "Linux-aarch64": "llm-hub-linux-aarch64", "Darwin-arm64": "llm-hub-macos-aarch64", "Darwin-x86_64": "llm-hub-macos-x86_64" };
const sys = `${spawnSync("uname", ["-s"]).stdout.toString().trim()}-${spawnSync("uname", ["-m"]).stdout.toString().trim()}`;
const asset = ASSET[sys] ?? "llm-hub-windows-x86_64.exe";
const rel = (tag, assets, o = {}) => ({ tag_name: tag, draft: false, prerelease: false, assets, ...o });
const a = (size, o = {}) => ({ name: asset, size, state: "uploaded", ...o });

// responses: { latest: obj|null (curl fails), list: array|null }
function run({ latest, list }, binBytes = 1000) {
  const dir = mkdtempSync(join(tmpdir(), "bsize-"));
  const bin = join(dir, "bin");
  writeFileSync(bin, Buffer.alloc(binBytes));
  writeFileSync(join(dir, "latest.json"), JSON.stringify(latest));
  writeFileSync(join(dir, "list.json"), JSON.stringify(list));
  const curl = join(dir, "curl");
  writeFileSync(curl, `#!/bin/sh
for last; do :; done
case "$last" in
  */releases/latest) ${latest == null ? "exit 22" : `cat "${dir}/latest.json"`} ;;
  *) ${list == null ? "exit 22" : `cat "${dir}/list.json"`} ;;
esac
`);
  chmodSync(curl, 0o755);
  const r = spawnSync("sh", [script, bin], {
    env: { ...process.env, PATH: `${dir}:${process.env.PATH}`, HARNESS_ORCH_HOME: mkdtempSync(join(tmpdir(), "orch-")) },
    encoding: "utf8",
  });
  return r;
}

test("latest with asset: fast path compares", () => {
  const r = run({ latest: rel("v2", [a(1000)]), list: null });
  assert.equal(r.status, 0);
  assert.match(r.stdout, /in v2/);
});
test("latest with asset: growth over limit fails", () => {
  assert.equal(run({ latest: rel("v2", [a(1000)]), list: null }, 1100).status, 1);
});
test("latest empty: falls back to newest stable release with asset", () => {
  const list = [rel("v4", [], {}), rel("v3", [a(1000)], { prerelease: true }), rel("v2", [a(500, { state: "starter" })]), rel("v1", [a(1000)])];
  const r = run({ latest: rel("v4", []), list });
  assert.equal(r.status, 0);
  assert.match(r.stdout, /in v1/);
});
test("fallback baseline still gates growth", () => {
  const r = run({ latest: rel("v4", []), list: [rel("v1", [a(1000)])] }, 1100);
  assert.equal(r.status, 1);
});
test("latest lookup fails: falls back to list", () => {
  const r = run({ latest: null, list: [rel("v1", [a(1000)])] });
  assert.equal(r.status, 0);
  assert.match(r.stdout, /in v1/);
});
test("no valid baseline fails closed", () => {
  const list = [rel("v3", [a(0)]), rel("v2", [{ name: `${asset}.sha256`, size: 5 }]), rel("v1", [a(9, { state: "open" })], { draft: true })];
  assert.equal(run({ latest: rel("v3", []), list }).status, 2);
  assert.equal(run({ latest: null, list: null }).status, 2);
});
