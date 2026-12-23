#!/usr/bin/env node
// Trusted release publishing. Build code never holds write access: it only uploads workflow artifacts.
// prepare (R51): create the empty stable release before any asset and mark it Latest right then when its version is
//   higher than the current Latest (--latest, else --latest=false). Reuses an existing release; verifies the tag commit.
//   The workflow runs it under the short release-latest lock. A lookup error fails closed; only a 404 means no Latest.
// upload: add one asset to the prepared stable release, never clobbering and never creating the release.
// verify: check five valid assets before the container job. It never edits Latest.
import { spawnSync } from "node:child_process";
import { statSync } from "node:fs";
import { basename } from "node:path";
import { fileURLToPath } from "node:url";

export const ASSETS = [
  "llm-hub-linux-x86_64",
  "llm-hub-linux-aarch64",
  "llm-hub-macos-x86_64",
  "llm-hub-macos-aarch64",
  "llm-hub-windows-x86_64.exe",
];

/** Real gh runner: returns { code, stdout, stderr }. */
export function realGh(args) {
  const r = spawnSync("gh", args, { encoding: "utf8" });
  return { code: r.status ?? 1, stdout: r.stdout ?? "", stderr: r.stderr ?? "" };
}

const notFound = (r) => /404|Not Found/i.test(r.stderr + r.stdout);
const json = (r) => JSON.parse(r.stdout || "null");

function getRelease(gh, repo, tag) {
  const r = gh(["api", `repos/${repo}/releases/tags/${tag}`]);
  if (r.code === 0) return json(r);
  if (notFound(r)) return null;
  throw new Error(`release lookup failed: ${r.stderr.trim()}`);
}

/** Resolve a tag to its commit sha, peeling annotated tag objects. Returns null when the tag is absent. */
function resolveTag(gh, repo, tag) {
  const r = gh(["api", `repos/${repo}/git/ref/tags/${tag}`]);
  if (r.code !== 0) {
    if (notFound(r)) return null;
    throw new Error(`tag lookup failed: ${r.stderr.trim()}`);
  }
  let obj = json(r).object;
  for (let depth = 0; obj?.type === "tag" && depth < 5; depth++) {
    const t = gh(["api", `repos/${repo}/git/tags/${obj.sha}`]);
    if (t.code !== 0) throw new Error(`tag object lookup failed: ${t.stderr.trim()}`);
    obj = json(t).object;
  }
  if (obj?.type !== "commit") throw new Error(`tag ${tag} does not resolve to a commit`);
  return obj.sha;
}

function checkTag(gh, repo, tag, sha) {
  const at = resolveTag(gh, repo, tag);
  if (at !== null && at !== sha) throw new Error(`tag ${tag} exists at ${at}, not ${sha}`);
  return at;
}

const ver = (t) => t.replace(/^v/, "").split(".").map((n) => Number.parseInt(n, 10) || 0);
export function higher(a, b) {
  const x = ver(a), y = ver(b);
  for (let i = 0; i < Math.max(x.length, y.length); i++) {
    if ((x[i] ?? 0) !== (y[i] ?? 0)) return (x[i] ?? 0) > (y[i] ?? 0);
  }
  return false;
}

/** Current Latest tag, or null on a confirmed 404. Any other error fails closed after retries. */
function currentLatest(gh, repo, lookups = 3) {
  let last = "";
  for (let i = 0; i < lookups; i++) {
    const r = gh(["api", `repos/${repo}/releases/latest`]);
    if (r.code === 0) return json(r).tag_name ?? null;
    if (notFound(r)) return null;
    last = r.stderr.trim();
  }
  throw new Error(`latest lookup failed: ${last}`);
}

/** True when tag must take Latest: no Latest yet, or a strictly higher number. Equal means already Latest. */
function wantsLatest(gh, repo, tag) {
  const cur = currentLatest(gh, repo);
  return cur === null || (cur !== tag && higher(tag, cur));
}

/** Create the empty stable release before any upload and mark it Latest when newest. Returns "created", "reused" or "reused-promoted". */
export function prepareRelease({ gh, repo, tag, sha }) {
  let rel = getRelease(gh, repo, tag);
  let result = "reused";
  const newest = wantsLatest(gh, repo, tag); // before any write: a lookup error stops here
  if (!rel) {
    checkTag(gh, repo, tag, sha);
    const c = gh(["release", "create", tag, "--repo", repo, "--target", sha, "--title", tag, "--generate-notes", newest ? "--latest" : "--latest=false"]);
    if (c.code === 0) {
      result = "created";
      rel = undefined;
    } else {
      rel = getRelease(gh, repo, tag); // a concurrent run won the create
      if (!rel) throw new Error(`create failed: ${c.stderr.trim()}`);
    }
  }
  if (rel && (rel.draft || rel.prerelease)) throw new Error(`release ${tag} is a draft or prerelease`);
  // Fail closed: the tag must now exist and point at this exact commit.
  const at = resolveTag(gh, repo, tag);
  if (at !== sha) throw new Error(`tag ${tag} resolves to ${at ?? "nothing"}, not ${sha}`);
  if (rel && newest) {
    const e = gh(["release", "edit", tag, "--repo", repo, "--latest"]);
    if (e.code !== 0) throw new Error(`mark latest failed: ${e.stderr.trim()}`);
    result = "reused-promoted";
  }
  return result;
}

const STALE_MS = 15 * 60 * 1000;
const validAsset = (a, name) => a.name === name && a.state === "uploaded" && a.size > 0;
/** A non-uploaded asset is stale when its age is unknown or over STALE_MS; a fresh one may be another run's active upload. */
function staleUpload(a, now) {
  const t = Date.parse(a.updated_at ?? a.created_at ?? "");
  return Number.isNaN(t) || now - t > STALE_MS;
}

/** Add one asset to the prepared stable release. Never creates the release. Returns "uploaded" or "skipped". */
export function uploadAsset({ gh, repo, tag, sha, file, attempts = 3, now = Date.now }) {
  const name = basename(file);
  if (statSync(file).size === 0) throw new Error(`empty asset: ${name}`);
  const check = (rel) => {
    if (!rel) throw new Error(`release ${tag} is not prepared`);
    if (rel.draft || rel.prerelease) throw new Error(`release ${tag} is a draft or prerelease`);
    const at = resolveTag(gh, repo, tag);
    if (at !== sha) throw new Error(`tag ${tag} resolves to ${at ?? "nothing"}, not ${sha}`);
  };
  let last = "";
  for (let i = 0; i < attempts; i++) {
    const rel = getRelease(gh, repo, tag);
    check(rel);
    const have = (rel.assets ?? []).find((a) => a.name === name);
    if (have && validAsset(have, name)) return "skipped"; // a duplicate winner or an earlier try already has it
    if (have) {
      if (have.state === "uploaded" || staleUpload(have, now())) {
        const d = gh(["api", "-X", "DELETE", `repos/${repo}/releases/assets/${have.id}`]); // empty or stale partial
        if (d.code !== 0 && !notFound(d)) { last = d.stderr.trim(); continue; }
      } else {
        last = `another upload of ${name} is active`;
        continue; // never delete a fresh upload
      }
    }
    const u = gh(["release", "upload", tag, file, "--repo", repo]);
    if (u.code === 0) return "uploaded";
    last = u.stderr.trim();
  }
  const fin = getRelease(gh, repo, tag);
  check(fin);
  if ((fin.assets ?? []).some((a) => validAsset(a, name))) return "skipped";
  throw new Error(`upload of ${name} failed: ${last}`);
}

/** Check five valid assets. Returns "ok" or "incomplete". Never edits Latest. */
export function verifyAssets({ gh, repo, tag }) {
  const rel = getRelease(gh, repo, tag);
  if (!rel || rel.draft || rel.prerelease) return "incomplete";
  const ok = ASSETS.every((n) => (rel.assets ?? []).some((a) => a.name === n && a.state === "uploaded" && a.size > 0));
  return ok ? "ok" : "incomplete";
}

export function main(argv, env = process.env, gh = realGh) {
  const [cmd, tag, a, b] = argv;
  const repo = env.GH_REPO;
  if (!repo || !tag) throw new Error("usage: publish-release.mjs prepare <tag> <sha> | upload <tag> <sha> <file> | verify <tag> (GH_REPO set)");
  if (cmd === "prepare") return prepareRelease({ gh, repo, tag, sha: a });
  if (cmd === "upload") return uploadAsset({ gh, repo, tag, sha: a, file: b });
  if (cmd === "verify") {
    const r = verifyAssets({ gh, repo, tag });
    if (r === "incomplete") throw new Error(`release ${tag} lacks five valid assets`);
    return r;
  }
  throw new Error(`unknown command: ${cmd}`);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  try {
    console.log(main(process.argv.slice(2)));
  } catch (e) {
    console.error(e.message);
    process.exit(1);
  }
}
