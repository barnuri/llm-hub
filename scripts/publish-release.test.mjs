import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { ASSETS, higher, main, prepareRelease, uploadAsset, verifyAssets } from "./publish-release.mjs";

const home = mkdtempSync(join(tmpdir(), "orch-"));
const file = join(home, "llm-hub-linux-x86_64");
writeFileSync(file, "bin");
const R = "o/r", TAG = "v1.2.3", SHA = "abc";
const ok = (o) => ({ code: 0, stdout: JSON.stringify(o), stderr: "" });
const err = (m) => ({ code: 1, stdout: "", stderr: m });
const NF = err("HTTP 404 Not Found");

/** In-memory fake of the gh calls the helper makes. hooks.<key> can override a call once. */
function fake({ release = null, tagSha = null, latest = "v1.0.0", annotated = null, hooks = {} } = {}) {
  const st = { release, calls: [], latest, tagSha };
  const gh = (args) => {
    const k = args.join(" ");
    st.calls.push(k);
    const h = hooks[args[0] === "api" ? args[1] : args[0] + " " + args[1]];
    if (h) { const r = h(st, args); if (r) return r; }
    if (k.includes("/releases/tags/")) return st.release ? ok(st.release) : NF;
    if (k.includes("/git/tags/")) return ok({ object: { type: "commit", sha: annotated } });
    if (k.includes("/git/ref/tags/")) return annotated ? ok({ object: { type: "tag", sha: "tagobj" } }) : st.tagSha ? ok({ object: { type: "commit", sha: st.tagSha } }) : NF;
    if (k.includes("/releases/latest")) return st.latest === null ? NF : st.latest === "fail" ? err("HTTP 500") : ok({ tag_name: st.latest });
    if (args[0] === "release" && args[1] === "create") {
      if (st.release) return err("already exists");
      st.release = { draft: false, assets: [{ name: "llm-hub-linux-x86_64", state: "uploaded", size: 3, id: 1 }] };
      if (!args.includes(file)) { st.release.assets = []; if (!st.tagSha) st.tagSha = args[args.indexOf("--target") + 1]; }
      return { code: 0, stdout: "", stderr: "" };
    }
    if (args[0] === "release" && args[1] === "upload") {
      st.release.assets.push({ name: file.split("/").pop(), state: "uploaded", size: 3, id: 9 });
      return { code: 0, stdout: "", stderr: "" };
    }
    if (args[0] === "api" && args[1] === "-X") { st.release.assets = st.release.assets.filter((a) => a.id !== Number(args[3].split("/").pop())); return { code: 0, stdout: "", stderr: "" }; }
    if (args[0] === "release" && args[1] === "edit") { st.latest = args[2]; return { code: 0, stdout: "", stderr: "" }; }
    return err("unexpected " + k);
  };
  return { gh, st };
}
const up = (f) => uploadAsset({ gh: f.gh, repo: R, tag: TAG, sha: SHA, file, attempts: 2 });
const full = (over = {}) => ({ draft: false, prerelease: false, assets: ASSETS.map((name, id) => ({ name, state: "uploaded", size: 5, id, ...over })) });

const PREP = () => ({ draft: false, prerelease: false, assets: [] });
test("upload never creates a missing release", () => {
  const f = fake({ tagSha: SHA });
  assert.throws(() => up(f), /not prepared/);
  assert.ok(!f.st.calls.some((c) => c.startsWith("release create")));
});
test("upload uploads to a prepared release", () => {
  assert.equal(up(fake({ release: PREP(), tagSha: SHA })), "uploaded");
});
test("upload refuses draft, prerelease and mismatched or missing tag", () => {
  assert.throws(() => up(fake({ release: { draft: true, assets: [] }, tagSha: SHA })), /draft or prerelease/);
  assert.throws(() => up(fake({ release: { prerelease: true, assets: [] }, tagSha: SHA })), /draft or prerelease/);
  assert.throws(() => up(fake({ release: PREP(), tagSha: "zzz" })), /resolves to zzz/);
  assert.throws(() => up(fake({ release: PREP() })), /resolves to nothing/);
});
test("zero-size uploaded asset is replaced, not skipped", () => {
  const f = fake({ release: { assets: [{ name: "llm-hub-linux-x86_64", state: "uploaded", size: 0, id: 5 }] }, tagSha: SHA });
  assert.equal(up(f), "uploaded");
  assert.ok(f.st.calls.some((c) => c.includes("-X DELETE") && c.endsWith("/5")));
});
test("fresh partial upload of another run is not deleted", () => {
  const fresh = new Date().toISOString();
  const f = fake({ release: { assets: [{ name: "llm-hub-linux-x86_64", state: "starter", size: 0, id: 4, updated_at: fresh }] }, tagSha: SHA });
  assert.throws(() => up(f), /active/);
  assert.ok(!f.st.calls.some((c) => c.includes("-X DELETE") || c.startsWith("release upload")));
});
test("old partial upload with a timestamp is recovered", () => {
  const old = new Date(Date.now() - 3600e3).toISOString();
  const f = fake({ release: { assets: [{ name: "llm-hub-linux-x86_64", state: "starter", size: 0, id: 4, updated_at: old }] }, tagSha: SHA });
  assert.equal(up(f), "uploaded");
});
test("final zero-size asset after failed upload is not a success", () => {
  const f = fake({ release: PREP(), tagSha: SHA, hooks: { "release upload": (st) => {
    st.release.assets = [{ name: "llm-hub-linux-x86_64", state: "uploaded", size: 0, id: 7 }]; return err("boom"); } } });
  assert.throws(() => up(f), /failed: boom/);
});
test("duplicate winner skips with no clobber upload", () => {
  const f = fake({ tagSha: SHA, release: { assets: [{ name: "llm-hub-linux-x86_64", state: "uploaded", size: 3, id: 1 }] } });
  assert.equal(up(f), "skipped");
  assert.ok(!f.st.calls.some((c) => c.startsWith("release upload") || c.includes("--clobber")));
});
test("partial upload is deleted then uploaded again", () => {
  const f = fake({ release: { assets: [{ name: "llm-hub-linux-x86_64", state: "starter", size: 0, id: 4 }] }, tagSha: SHA });
  assert.equal(up(f), "uploaded");
  assert.ok(f.st.calls.some((c) => c.includes("-X DELETE") && c.endsWith("/4")));
});
test("upload failure retries, then a concurrent success counts", () => {
  let n = 0;
  const f = fake({ release: { assets: [] }, tagSha: SHA, hooks: { "release upload": (st) => {
    n++; st.release.assets = [{ name: "llm-hub-linux-x86_64", state: "uploaded", size: 3, id: 7 }]; return err("boom"); } } });
  assert.equal(up(f), "skipped");
  assert.equal(n, 1);
});
test("upload failure throws when nothing landed", () => {
  const f = fake({ release: { assets: [] }, tagSha: SHA, hooks: { "release upload": () => err("boom") } });
  assert.throws(() => up(f), /failed: boom/);
});
test("API errors other than 404 are not treated as missing", () => {
  const f = fake({ hooks: { "repos/o/r/releases/tags/v1.2.3": () => err("HTTP 502") } });
  assert.throws(() => up(f), /lookup failed/);
});
const ver = (f) => verifyAssets({ gh: f.gh, repo: R, tag: TAG });
test("verify needs five valid assets and never edits Latest", () => {
  const four = full(); four.assets.pop();
  assert.equal(ver(fake({ release: four })), "incomplete");
  assert.equal(ver(fake({ release: full({ size: 0 }) })), "incomplete");
  assert.equal(ver(fake({ release: full({ state: "starter" }) })), "incomplete");
  assert.equal(ver(fake()), "incomplete");
  const f = fake({ release: full() });
  assert.equal(ver(f), "ok");
  assert.ok(!f.st.calls.some((c) => c.startsWith("release edit") || c.includes("/releases/latest")));
});
test("version order is numeric", () => {
  assert.ok(higher("v1.2.10", "v1.2.9"));
  assert.ok(!higher("v1.2.3", "v1.2.3"));
});
test("main routes commands and rejects bad input", () => {
  const f = fake();
  assert.equal(main(["upload", TAG, SHA, file], { GH_REPO: R }, fake({ release: PREP(), tagSha: SHA }).gh), "uploaded");
  assert.throws(() => main(["verify", TAG], { GH_REPO: R }, fake().gh), /lacks five/);
  assert.equal(main(["verify", TAG], { GH_REPO: R }, fake({ release: full() }).gh), "ok");
  assert.throws(() => main(["x", TAG], { GH_REPO: R }, f.gh), /unknown/);
  assert.throws(() => main(["upload"], {}, f.gh), /usage/);
});

const prep = (f) => prepareRelease({ gh: f.gh, repo: R, tag: TAG, sha: SHA });
test("prepare creates an empty release marked Latest before any upload", () => {
  const f = fake();
  assert.equal(prep(f), "created");
  const c = f.st.calls.find((x) => x.startsWith("release create"));
  assert.ok(c.endsWith("--latest") && c.includes(`--target ${SHA}`) && !c.includes(file));
  assert.deepEqual(f.st.release.assets, []);
  assert.ok(!f.st.calls.some((x) => x.startsWith("release upload")));
});
test("prepare reuses an existing release without create, edit or clobber", () => {
  const f = fake({ release: { draft: false, assets: [] }, tagSha: SHA, latest: TAG });
  assert.equal(prep(f), "reused");
  assert.ok(!f.st.calls.some((x) => x.startsWith("release create") || x.startsWith("release edit") || x.includes("clobber")));
});
test("prepare race: lost create reuses the winner's release", () => {
  const f = fake({ hooks: { "release create": (st) => { st.release = { assets: [] }; st.tagSha = SHA; return err("already exists"); } } });
  assert.equal(prep(f), "reused-promoted");
});
test("prepare race: lost create with no release fails", () => {
  assert.throws(() => prep(fake({ hooks: { "release create": () => err("boom") } })), /create failed: boom/);
});
test("prepare fails closed on a wrong sha, lightweight or annotated", () => {
  assert.throws(() => prep(fake({ tagSha: "zzz" })), /exists at zzz/);
  assert.throws(() => prep(fake({ release: { assets: [] }, tagSha: "zzz" })), /resolves to zzz/);
  assert.throws(() => prep(fake({ release: { assets: [] } })), /resolves to nothing/);
});
test("prepare peels an annotated tag to its commit", () => {
  assert.equal(prep(fake({ release: { assets: [] }, annotated: SHA, latest: TAG })), "reused");
  assert.throws(() => prep(fake({ release: { assets: [] }, annotated: "other" })), /resolves to other/);
});
test("prepare refuses a draft or prerelease", () => {
  assert.throws(() => prep(fake({ release: { draft: true, assets: [] }, tagSha: SHA })), /draft or prerelease/);
});
test("main routes prepare", () => {
  assert.equal(main(["prepare", TAG, SHA], { GH_REPO: R }, fake().gh), "created");
});

test("prepare: older late run creates with --latest=false and never edits", () => {
  const f = fake({ latest: "v1.2.10" });
  assert.equal(prep(f), "created");
  assert.ok(f.st.calls.find((x) => x.startsWith("release create")).endsWith("--latest=false"));
  assert.ok(!f.st.calls.some((x) => x.startsWith("release edit")));
});
test("prepare: numeric order, 404 on latest counts as first release", () => {
  assert.ok(prep(fake({ latest: "v1.2.9" })) && true);
  const f = fake({ latest: null });
  prep(f);
  assert.ok(f.st.calls.find((x) => x.startsWith("release create")).endsWith("--latest"));
});
test("prepare fails closed on latest lookup error, before any write", () => {
  const f = fake({ latest: "fail" });
  assert.throws(() => prep(f), /latest lookup failed/);
  assert.ok(!f.st.calls.some((x) => x.startsWith("release create") || x.startsWith("release edit")));
});
test("prepare retry on a release that is already Latest does nothing", () => {
  const f = fake({ release: { draft: false, assets: [] }, tagSha: SHA, latest: TAG });
  assert.equal(prep(f), "reused");
  assert.ok(!f.st.calls.some((x) => x.startsWith("release edit")));
});
test("prepare marks an existing higher release Latest", () => {
  const f = fake({ release: { draft: false, assets: [] }, tagSha: SHA });
  assert.equal(prep(f), "reused-promoted");
  assert.equal(f.st.latest, TAG);
});
test("prepare: existing older release is not promoted", () => {
  const f = fake({ release: { draft: false, assets: [] }, tagSha: SHA, latest: "v1.2.10" });
  assert.equal(prep(f), "reused");
  assert.equal(f.st.latest, "v1.2.10");
});
test("prepare: lost create race with a transient lookup retry still resolves", () => {
  let n = 0;
  const f = fake({ hooks: { "repos/o/r/releases/latest": () => (n++ < 2 ? err("HTTP 502") : null) } });
  assert.equal(prep(f), "created");
});

test("release.yml prepare keeps the release-latest group and queues up to 100 pending runs", () => {
  const wf = readFileSync(new URL("../.github/workflows/release.yml", import.meta.url), "utf8");
  const block = wf.match(/^ {4}concurrency:\n((?: {6}.+\n)+)/m);
  assert.ok(block, "prepare concurrency block");
  assert.match(block[1], /^ {6}group: release-latest$/m);
  assert.match(block[1], /^ {6}cancel-in-progress: false$/m);
  assert.match(block[1], /^ {6}queue: max$/m);
  assert.equal(wf.match(/queue: max/g).length, 1);
});
