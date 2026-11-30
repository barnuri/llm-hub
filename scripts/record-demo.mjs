// Records a demo tour of the llm-hub UI (every page, dark then light) and writes docs/demo.gif and docs/demo.mp4.
// Usage: node scripts/record-demo.mjs [hub-url]
// Set DEMO_BROWSER_CHANNEL=chrome (or msedge) to use an installed browser; DEMO_REDACT="a,b" adds literals to hide; DEMO_GATEWAY="name" adds names to show as "gateway" (remote profiles from /api/profiles are added automatically).
// Requires: playwright (dev dependency), ffmpeg and trash on PATH.
import { chromium } from "playwright";
import { execFileSync } from "node:child_process";
import { mkdirSync, readdirSync } from "node:fs";
import { join } from "node:path";

const HUB_URL = (process.argv[2] || "http://127.0.0.1:8888").replace(/\/$/, "");
const VIDEO_DIR = join(".playwright-mcp", "demo-video");
const GIF = "docs/demo.gif";
const MP4 = "docs/demo.mp4";
const SIZE = { width: 1280, height: 760 };
const DARK_PAGES = ["overview", "insights", "errors", "stats", "models", "auto", "profiles", "keys", "setup"];
const LIGHT_PAGES = ["overview", "models", "profiles"];
const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// Hides personal and internal data that real hub data shows. Runs in the page on every DOM change.
// Built-in: e-mails, hostnames other than localhost/127.0.0.1, API keys and tokens.
// Extra literals come from DEMO_REDACT (comma separated) and from account-like fields of /api/*.
const sensitiveKey = /login|account|owner|org|tenant|user|email|name_with_owner/i;
const harvest = (value, key, out) => {
  if (typeof value === "string") {
    if (sensitiveKey.test(key) && value.length >= 3) out.add(value);
  } else if (Array.isArray(value)) value.forEach((item) => harvest(item, key, out));
  else if (value && typeof value === "object") for (const [k, v] of Object.entries(value)) harvest(v, k, out);
};
const literals = new Set((process.env.DEMO_REDACT || "").split(",").map((item) => item.trim()).filter(Boolean));
for (const api of ["profiles", "keys", "setup"]) {
  try {
    const response = await fetch(`${HUB_URL}/api/${api}`);
    if (response.ok) harvest(await response.json(), "", literals);
  } catch {}
}
// A remote profile (not loopback, not the Copilot profile) may name a company gateway.
// Its name, label and display name become "gateway", so ids like "<profile>/<model>" read "gateway/<model>".
const gatewayNames = new Set((process.env.DEMO_GATEWAY || "").split(",").map((item) => item.trim()).filter(Boolean));
try {
  const response = await fetch(`${HUB_URL}/api/profiles`);
  const { profiles = [] } = response.ok ? await response.json() : {};
  for (const profile of profiles) {
    let host = "";
    try { host = new URL(profile.base_url).hostname; } catch {}
    if (profile.copilot || !host || ["localhost", "127.0.0.1", "::1", "[::1]"].includes(host)) continue;
    for (const name of [profile.name, profile.label, profile.display_name]) if (name && name.length >= 3) gatewayNames.add(name);
  }
} catch {}
const escapeRegex = (text) => text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
const literalSource = [...literals].sort((a, b) => b.length - a.length).map(escapeRegex).join("|");

const gatewaySource = [...gatewayNames].sort((a, b) => b.length - a.length).map(escapeRegex).join("|");

const REDACT = `(() => {
  const gateway = ${JSON.stringify(gatewaySource)};
  const literal = ${JSON.stringify(literalSource)};
  const patterns = [
    /[\\w.+-]+@[\\w-]+(?:\\.[\\w-]+)+/g,
    /\\b(?:sk|pk|rk)-[\\w-]{8,}/g,
    /\\b(?:ghp|gho|ghu|ghs|ghr)_\\w{8,}/g,
    /\\b[\\w-]{1,6}\\.\\.\\.[\\w-]{2,6}\\b/g,
    /github_pat_\\w{8,}/g,
    /Bearer\\s+[\\w.~+\\/-]{8,}/gi,
    /\\b(?!(?:localhost|127\\.0\\.0\\.1)\\b)(?:[a-z0-9-]+\\.)+[a-z]{2,}(?::\\d+)?(?=[\\/\\s"'<)]|$)/gi,
  ];
  const gatewayPatterns = [[/\\bLLM[ -]Gateway\\b/gi, "gateway"]];
  if (gateway) {
    gatewayPatterns.push([new RegExp("(?<![\\\\w])(?:" + gateway + ")/[\\\\w.:@-]+(?:/[\\\\w.:@-]+)*", "gi"), "provider/model"]);
    gatewayPatterns.push([new RegExp("(?<![\\\\w])(?:" + gateway + ")/$", "gi"), "provider/"]);
    gatewayPatterns.push([new RegExp("(?<![\\\\w])(?:" + gateway + ")(?![\\\\w])", "gi"), "gateway"]);
  }
  if (literal) patterns.push(new RegExp(literal, "gi"));
  const clean = (value) => {
    let out = value;
    for (const [pattern, text] of gatewayPatterns) out = out.replace(pattern, text);
    for (const pattern of patterns) out = out.replace(pattern, (m) => (/^bearer/i.test(m) ? "Bearer ***" : "example"));
    return out;
  };
  const scrub = (root) => {
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      const value = clean(node.nodeValue);
      if (value !== node.nodeValue) node.nodeValue = value;
    }
    for (const input of root.querySelectorAll ? root.querySelectorAll("input,textarea") : []) {
      const value = clean(input.value || "");
      if (value !== input.value) input.value = value;
    }
  };
  const run = () => document.body && scrub(document.body);
  new MutationObserver(run).observe(document, { subtree: true, childList: true, characterData: true });
  setInterval(run, 200);
})()`;

if (readdirSync(".playwright-mcp", { withFileTypes: true }).some((entry) => entry.name === "demo-video")) {
  execFileSync("trash", [VIDEO_DIR]);
}
mkdirSync(VIDEO_DIR, { recursive: true });

const browser = await chromium.launch({ headless: false, channel: process.env.DEMO_BROWSER_CHANNEL || undefined });
const context = await browser.newContext({ viewport: SIZE, recordVideo: { dir: VIDEO_DIR, size: SIZE }, colorScheme: "dark" });
await context.addInitScript(`try { if (!localStorage.getItem("llm-hub-theme")) localStorage.setItem("llm-hub-theme", "dark"); } catch {}`);
await context.addInitScript(REDACT);
const page = await context.newPage();

const visit = async (id, ms = 1800) => {
  await page.goto(`${HUB_URL}/${id}`);
  await page.waitForLoadState("domcontentloaded").catch(() => undefined);
  await pause(ms);
};

for (const id of DARK_PAGES) {
  await visit(id);
  if (id === "models") {
    const search = page.getByPlaceholder("Filter models…");
    if (await search.count()) {
      await search.fill("claude");
      await pause(1200);
      await search.fill("");
      await pause(500);
    }
  }
}

await page.getByText("Light", { exact: true }).first().click();
await pause(1200);
for (const id of LIGHT_PAGES) await visit(id, 1500);

await context.close();
await browser.close();

const webm = readdirSync(VIDEO_DIR).find((name) => name.endsWith(".webm"));
if (!webm) throw new Error("no video produced");
execFileSync("ffmpeg", ["-y", "-loglevel", "error", "-i", join(VIDEO_DIR, webm), "-vf",
  "fps=6,scale=960:-1:flags=lanczos,split[a][b];[a]palettegen=max_colors=96:stats_mode=diff[p];[b][p]paletteuse=dither=bayer:bayer_scale=5:diff_mode=rectangle", GIF], { stdio: "inherit" });
execFileSync("ffmpeg", ["-y", "-loglevel", "error", "-i", join(VIDEO_DIR, webm), "-vf", "scale=1024:-2:flags=lanczos,fps=24",
  "-c:v", "libx264", "-pix_fmt", "yuv420p", "-crf", "28", "-preset", "slow", "-movflags", "+faststart", "-an", MP4], { stdio: "inherit" });
execFileSync("trash", [VIDEO_DIR]);
console.log(`wrote ${GIF} and ${MP4}`);
