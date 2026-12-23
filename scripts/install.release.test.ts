import { expect, test } from "bun:test";
import { mkdtempSync, writeFileSync, chmodSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const dir = import.meta.dir;
const asset = (name: string, size = 5, state = "uploaded") => ({
  name, size, state, browser_download_url: `https://dl/${name}`,
});
const rel = (tag: string, assets: object[], o: object = {}) => ({
  tag_name: tag, draft: false, prerelease: false, assets, ...o,
});
const A = "llm-hub-linux-x86_64";

// Runs resolve_asset_url from install.sh with a fake curl serving `routes` (url substring -> body | "FAIL").
function resolve(routes: Record<string, unknown>) {
  const tmp = mkdtempSync(join(tmpdir(), "inst-"));
  const log = join(tmp, "calls.log");
  const curl = join(tmp, "curl");
  const map = join(tmp, "routes.json");
  writeFileSync(map, JSON.stringify(routes));
  writeFileSync(curl, `#!/bin/sh
for a; do u="$a"; done
echo "$u" >> "${log}"
bun -e 'const r=JSON.parse(require("fs").readFileSync(process.argv[1],"utf8"));const u=process.argv[2];const k=Object.keys(r).filter(x=>u.includes(x)).sort((a,b)=>b.length-a.length)[0];if(!k||r[k]==="FAIL")process.exit(22);process.stdout.write(JSON.stringify(r[k]))' "${map}" "$u"
`);
  chmodSync(curl, 0o755);
  const src = readFileSync(join(dir, "install.sh"), "utf8");
  const start = src.indexOf("# Reads release JSON");
  const end = src.indexOf("install_binary() {");
  writeFileSync(join(tmp, "fn.sh"), 'REPO=o/r\n' + src.slice(start, end));
  const r = Bun.spawnSync(["sh", "-c", `. "${tmp}/fn.sh"; resolve_asset_url ${A}`], {
    env: { ...process.env, PATH: `${tmp}:${process.env.PATH}` },
  });
  return { out: r.stdout.toString().trim(), code: r.exitCode, calls: readFileSync(log, "utf8").trim().split("\n") };
}
const L = "releases/latest";
const LIST = "releases?per_page=100&page=1";
const EMPTY = "releases?per_page=100&page=2";

test("fast path: latest has the asset, one call", () => {
  const r = resolve({ [L]: rel("v1.2.0", [asset(A)]) });
  expect(r.out).toBe(`https://dl/${A}`);
  expect(r.calls.length).toBe(1);
});
test("empty latest falls back to newest stable with nonempty exact asset", () => {
  const r = resolve({
    [L]: rel("v3.0.0", []),
    [LIST]: [
      rel("v3.0.0", []),
      rel("v2.9.0", [asset(A, 0)]),
      rel("v2.8.0", [asset("llm-hub-linux-aarch64")]),
      rel("v2.7.0", [asset(A, 5, "starter")]),
      rel("v2.6.0", [asset(A)], { draft: true }),
      rel("v2.5.0", [asset(A)], { prerelease: true }),
      rel("v2.4.0-rc1", [asset(A)]),
      rel("v2.10.0", [{ ...asset(A), browser_download_url: "https://dl/ten" }]),
      rel("v2.3.0", [asset(A)]),
    ],
    [EMPTY]: [],
  });
  expect(r.out).toBe("https://dl/ten");
});
test("pagination reaches page 2", () => {
  const r = resolve({
    [L]: "FAIL",
    [LIST]: [rel("v1.0.0", [])],
    [EMPTY]: [rel("v0.9.0", [{ ...asset(A), browser_download_url: "https://dl/p2" }])],
    "page=3": [],
  });
  expect(r.out).toBe("https://dl/p2");
});
test("wrong architecture only: no candidate, nonzero", () => {
  const r = resolve({ [L]: rel("v1.0.0", [asset("llm-hub-linux-aarch64")]), [LIST]: [rel("v1.0.0", [asset("llm-hub-linux-aarch64")])], [EMPTY]: [] });
  expect(r.code).not.toBe(0);
});
test("API failures: nonzero so the caller falls back", () => {
  const r = resolve({ [L]: "FAIL", [LIST]: "FAIL" });
  expect(r.code).not.toBe(0);
});
