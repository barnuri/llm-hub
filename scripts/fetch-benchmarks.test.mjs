import assert from "node:assert/strict";
import { test } from "node:test";
import { SOURCES, build, normalize, parseAider, parseSweBench, scale } from "./fetch-benchmarks.mjs";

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
  assert.equal(data.models[0].quality, 6.7);
  assert.equal(data.models[0].scores[0].raw, 64);
  assert.equal(data.models[0].scores[0].fetched, "2026-12-05");
  assert.equal(data.sources.length, 2);
});

test("scale clamps to 0-10 between the floor and the top", () => {
  assert.equal(scale(60, { floor: 40, top: 80 }), 5);
  assert.equal(scale(10, { floor: 40, top: 80 }), 0);
  assert.equal(scale(95, { floor: 40, top: 80 }), 10);
});
