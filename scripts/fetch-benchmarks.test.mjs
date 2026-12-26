import assert from "node:assert/strict";
import { test } from "node:test";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import {
  FETCHERS,
  SOURCES,
  build,
  collect,
  normalize,
  parseAider,
  parseArena,
  parseArtificialAnalysis,
  parseBridgeBench,
  parseHfOpenLlm,
  carryOver,
  parseSweBench,
  scale,
  weightOf,
} from "./fetch-benchmarks.mjs";

const fixture = (name) => readFileSync(new URL(`./fixtures/${name}`, import.meta.url), "utf8");
const source = (id) => SOURCES.find((entry) => entry.id === id);

test("normalize maps provider ids and leaderboard names to one key", () => {
  assert.equal(normalize("anthropic.claude-opus-4-5-20251101-v1:0"), "claude-opus-4-5");
  assert.equal(normalize("copilot/claude-opus-4.6"), "claude-opus-4-6");
  assert.equal(normalize("openai.gpt-oss-120b-1:0"), "gpt-oss-120b");
  assert.equal(normalize("gpt-5-2025-08-07"), "gpt-5");
  assert.equal(normalize("o3 (high)"), "o3");
  assert.equal(normalize("gemma-3-27b-it"), "gemma-3-27b");
  assert.equal(normalize("Qwen3 32B"), "qwen3-32b");
  assert.equal(normalize("claude-4-5-opus"), "claude-opus-4-5");
});

test("parseSweBench keeps single-model mini-SWE-agent runs only", () => {
  const rows = parseSweBench({
    leaderboards: [
      {
        name: "Verified",
        results: [
          { name: "A", resolved: 70, date: "2026-01-01", tags: ["Model: gpt-5-mini-2025-08-07", "Mini: 2.0.0"] },
          { name: "B", resolved: 80, date: "2026-01-01", tags: ["Model: gpt-5", "Model: o3", "Mini: 2.0.0"] },
          { name: "C", resolved: 90, date: "2026-01-01", tags: ["Model: gpt-5"] },
        ],
      },
    ],
  });
  assert.deepEqual(rows, [{ key: "gpt-5-mini", raw: 70, label: "A", date: "2026-01-01" }]);
});

test("parseAider reads the pass rate and skips model combinations", () => {
  const yaml = [
    "- dirname: a",
    "  model: gpt-4.1",
    "  pass_rate_2: 52.4",
    "  date: 2025-04-14",
    "- dirname: b",
    "  model: o3 (high) + gpt-4.1",
    "  pass_rate_2: 82.7",
  ].join("\n");
  assert.deepEqual(parseAider(yaml), [{ key: "gpt-4-1", raw: 52.4, label: "gpt-4.1", date: "2025-04-14" }]);
});

test("build keeps the best row per source and averages sources", () => {
  const data = build(
    [
      { source: SOURCES[0], rows: [{ key: "m", raw: 40, label: "x", date: "d" }, { key: "m", raw: 64, label: "y", date: "d" }] },
      { source: SOURCES[1], rows: [{ key: "m", raw: 72, label: "z", date: "d" }] },
    ],
    "2026-12-05",
  );
  assert.equal(data.models.length, 1);
  // SWE-bench 64 -> 6, Aider 72 -> 7.4, mean 6.7.
  // Weighted 3:2 inside the coding kind: (6 * 3 + 7.4 * 2) / 5 = 6.6.
  assert.equal(data.models[0].quality, 6.6);
  assert.deepEqual(data.models[0].quality_by_kind, { coding: 6.6 });
  assert.equal(data.models[0].scores[0].raw, 64);
  assert.equal(data.models[0].scores[0].fetched, "2026-12-05");
  assert.equal(data.sources.length, SOURCES.length);
});

test("scale clamps to 0-10 between the floor and the top", () => {
  assert.equal(scale(60, { floor: 40, top: 80 }), 5);
  assert.equal(scale(10, { floor: 40, top: 80 }), 0);
  assert.equal(scale(95, { floor: 40, top: 80 }), 10);
});

test("normalize keeps free tags, vendor prefixes and flash variants apart from the model", () => {
  assert.equal(normalize("meta-llama/llama-3.3-70b-instruct:free"), "llama-3-3-70b");
  assert.equal(normalize("openrouter/qwen/qwen3-coder:free"), "qwen3-coder");
  assert.equal(normalize("glm-4.5-air-free"), "glm-4-5-air");
  assert.equal(normalize("deepseek-v3.2-exp"), "deepseek-v3-2-exp");
  assert.equal(normalize("DeepSeek-V4.1-Flash-20260910 (Max)"), "deepseek-v4-1-flash");
  assert.notEqual(normalize("gemini-2.5-flash-lite"), normalize("gemini-2.5-flash"));
});

test("parseArtificialAnalysis reads the intelligence index and skips unscored models", () => {
  const rows = parseArtificialAnalysis(JSON.parse(fixture("artificial-analysis-free.json")));
  assert.deepEqual(
    rows.map((row) => [row.key, row.raw]),
    [["acme-alpha-1-5", 50], ["acme-beta-flash-lite", 30]],
  );
});

test("parseArena keeps the overall category and keeps the best of a model's variants", () => {
  const rows = parseArena(JSON.parse(fixture("lmarena-rows.json")));
  assert.ok(rows.length >= 6);
  assert.ok(rows.every((row) => row.raw < 1650), "the coding-category row is dropped");
  assert.ok(rows.some((row) => row.key === "claude-opus-5-5"));
  assert.ok(rows.every((row) => /^\d{4}-\d{2}-\d{2}$/.test(row.date)));
});

test("parseBridgeBench reads a CSV and a JSON export and skips bad rows", () => {
  const csv = parseBridgeBench(fixture("bridgebench-export.csv"));
  assert.deepEqual(csv.map((row) => [row.key, row.raw]), [["acme-alpha-1-5", 700], ["acme-beta-flash", 500]]);
  const json = parseBridgeBench('{"models":[{"name":"Acme Alpha 1.5","score":610}]}');
  assert.deepEqual(json.map((row) => [row.key, row.raw]), [["acme-alpha-1-5", 610]]);
});

test("build weights sources per kind and leaves a chat-only model without a coding quality", () => {
  const data = build(
    [
      { source: source("swe-bench-verified-bash-only"), rows: [{ key: "m", raw: 80, label: "m", date: "d" }] },
      { source: source("lmarena-text-overall"), rows: [{ key: "m", raw: 1550, label: "m", date: "d" }, { key: "c", raw: 1325, label: "c", date: "d" }] },
      { source: source("artificial-analysis-intelligence-index"), rows: [{ key: "m", raw: 35, label: "m", date: "d" }] },
    ],
    "2026-12-14",
  );
  const byKey = Object.fromEntries(data.models.map((model) => [model.key, model]));
  // coding: SWE 10 (weight 3) and AA 5 (weight 2): (30 + 10) / 5 = 8. chat: Arena 10 (3) and AA 5 (1): 35 / 4 = 8.75 -> 8.8.
  assert.deepEqual(byKey.m.quality_by_kind, { coding: 8, chat: 8.8 });
  assert.equal(byKey.m.quality, 8);
  assert.deepEqual(byKey.c.quality_by_kind, { chat: 5 });
  assert.equal(byKey.c.quality, 5);
  assert.equal(weightOf(source("artificial-analysis-intelligence-index"), "coding"), 2);
  assert.equal(weightOf(source("lmarena-text-overall"), "coding"), 0);
});

test("collect marks a failing source unavailable and never invents its scores", async () => {
  const rows = [{ key: "m", raw: 60, label: "m", date: "d" }];
  const fetchers = Object.fromEntries(SOURCES.map((entry) => [entry.id, async () => rows]));
  fetchers["artificial-analysis-intelligence-index"] = async () => {
    throw new Error("no API key");
  };
  fetchers["bridgebench-overall"] = async () => [];
  const { perSource, statuses } = await collect({ env: {} }, fetchers);
  assert.equal(perSource.length, SOURCES.length - 2);
  assert.equal(statuses["artificial-analysis-intelligence-index"].status, "unavailable");
  assert.match(statuses["artificial-analysis-intelligence-index"].note, /no API key/);
  const data = build(perSource, "2026-12-14", statuses);
  const aa = data.sources.find((entry) => entry.id === "artificial-analysis-intelligence-index");
  assert.equal(aa.status, "unavailable");
  assert.ok(data.models.every((model) => model.scores.every((score) => score.source !== aa.id)));
});

test("the AA fetcher needs a key and the BridgeBench fetcher needs an export file", async () => {
  await assert.rejects(FETCHERS["artificial-analysis-intelligence-index"](source("artificial-analysis-intelligence-index"), { env: {} }), /ARTIFICIAL_ANALYSIS_API_KEY/);
  await assert.rejects(FETCHERS["artificial-analysis-intelligence-index"](source("artificial-analysis-intelligence-index"), { env: { ARTIFICIAL_ANALYSIS_API_KEY_FILE: "/nonexistent/key" } }), /ENOENT/);
  await assert.rejects(FETCHERS["bridgebench-overall"](source("bridgebench-overall"), { env: {} }), /--bridgebench-file/);
  const file = fileURLToPath(new URL("./fixtures/bridgebench-export.csv", import.meta.url));
  const rows = await FETCHERS["bridgebench-overall"](source("bridgebench-overall"), { env: {}, bridgebenchFile: file });
  assert.equal(rows.length, 2);
  const viaEnv = await FETCHERS["bridgebench-overall"](source("bridgebench-overall"), { env: { BRIDGEBENCH_EXPORT: file } });
  assert.equal(viaEnv.length, 2);
});

test("parseHfOpenLlm keeps official publishers only, from the recorded fixture", () => {
  const rows = parseHfOpenLlm(JSON.parse(fixture("hf-open-llm-rows.json")));
  assert.deepEqual(rows.map((row) => row.key).sort(), ["llama-3-3-70b", "qwen2-5-72b"]);
  const qwen = rows.find((row) => row.key === "qwen2-5-72b");
  assert.equal(Math.round(qwen.raw), 48);
  assert.equal(qwen.date, "2024-10-16");
});

test("carryOver keeps the last good values of a failed source with their age", () => {
  const previous = {
    sources: [{ id: "lmarena-text-overall", last_ok: "2026-12-01" }],
    models: [{ key: "gpt-oss-120b", scores: [{ source: "lmarena-text-overall", raw: 1350, label: "gpt-oss", date: "2026-11-22", fetched: "2026-12-01" }] }],
  };
  const statuses = { "lmarena-text-overall": { status: "unavailable", note: "HTTP 503" } };
  const { perSource } = carryOver(previous, [], statuses);
  assert.equal(statuses["lmarena-text-overall"].status, "stale");
  assert.equal(statuses["lmarena-text-overall"].last_ok, "2026-12-01");
  const data = build(perSource, "2026-12-16", statuses);
  const model = data.models.find((entry) => entry.key === "gpt-oss-120b");
  assert.equal(model.scores[0].fetched, "2026-12-01");
  assert.equal(data.sources.find((source) => source.id === "lmarena-text-overall").last_ok, "2026-12-01");
});

test("the coding arena source fills arena_coding only and never changes coding or chat", async () => {
  const page = { rows: [
    { row: { category: "coding", model_name: "qwen3-32b", rating: 1350, leaderboard_publish_date: "2026-12-24" } },
    { row: { category: "overall", model_name: "qwen3-32b", rating: 1500, leaderboard_publish_date: "2026-12-24" } },
  ] };
  assert.deepEqual(parseArena(page, "coding").map((row) => row.raw), [1350]);

  const urls = [];
  const original = globalThis.fetch;
  globalThis.fetch = async (url) => {
    urls.push(url);
    return { ok: true, text: async () => JSON.stringify(page) };
  };
  let rows;
  try {
    rows = await FETCHERS["lmarena-text-coding"](source("lmarena-text-coding"), { env: {} });
  } finally {
    globalThis.fetch = original;
  }
  assert.match(decodeURIComponent(urls[0]), /"category"='coding'/);

  const data = build(
    [
      { source: source("lmarena-text-overall"), rows: [{ key: "qwen3-32b", raw: 1325, label: "q", date: "d" }] },
      { source: source("lmarena-text-coding"), rows: [...rows, { key: "coding-only-7b", raw: 1300, label: "c", date: "d" }] },
    ],
    "2026-12-27",
  );
  assert.deepEqual(data.models.map((model) => model.key), ["qwen3-32b"]);
  assert.deepEqual(data.models[0].quality_by_kind, { chat: 5, arena_coding: 5 });
  assert.equal(data.models[0].quality, 5);
});
