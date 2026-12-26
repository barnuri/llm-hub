#!/usr/bin/env node
// Fetches public coding leaderboards and writes data/model-benchmarks.json for Smart Auto.
// Usage: node scripts/fetch-benchmarks.mjs [--out data/model-benchmarks.json] [--date YYYY-MM-DD]
import { readFileSync, writeFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

/**
 * Sources. `kinds` maps a source to task kinds: `coding` feeds the planning, investigation,
 * implementation and validation roles, `chat` feeds the conversation role, `arena_coding` only ranks the
 * local coding-agent suggestions. `weight` is the source's
 * share inside a kind. The Rust side reads only the per-kind quality this script writes.
 */
export const SOURCES = [
  {
    id: "swe-bench-verified-bash-only",
    name: "SWE-bench Verified (mini-SWE-agent, bash only)",
    url: "https://raw.githubusercontent.com/SWE-bench/swe-bench.github.io/master/data/leaderboards.json",
    metric: "% resolved",
    kinds: ["coding"],
    weight: 3,
    // 40% resolved maps to quality 0 and 80% to 10, so the scale separates current models.
    floor: 40,
    top: 80,
  },
  {
    id: "aider-polyglot",
    name: "Aider polyglot",
    url: "https://raw.githubusercontent.com/Aider-AI/aider/main/aider/website/_data/polyglot_leaderboard.yml",
    metric: "% pass rate (2 tries)",
    kinds: ["coding"],
    weight: 2,
    // 20% pass rate maps to quality 0 and 90% to 10.
    floor: 20,
    top: 90,
  },
  {
    id: "artificial-analysis-intelligence-index",
    name: "Artificial Analysis Intelligence Index",
    url: "https://artificialanalysis.ai/api/v2/language/models/free",
    metric: "Intelligence Index (0-100)",
    kinds: ["coding", "chat"],
    // Coding weight 2, chat weight 1: the index mixes coding, agentic and reasoning evaluations.
    weights: { coding: 2, chat: 1 },
    floor: 10,
    top: 60,
    attribution: "Data: Artificial Analysis, https://artificialanalysis.ai/",
    terms: "https://artificialanalysis.ai/data-api/docs (free API: x-api-key, 100 requests per 24 hours, attribution required)",
    envKey: "ARTIFICIAL_ANALYSIS_API_KEY",
    note: "The site's terms forbid scraping, so only the official API is used. AA no longer publishes a separate Coding Index.",
  },
  {
    id: "lmarena-text-overall",
    name: "LMArena text leaderboard, overall (Elo)",
    url: "https://huggingface.co/datasets/lmarena-ai/leaderboard-dataset",
    metric: "Arena rating (Elo)",
    kinds: ["chat"],
    weight: 3,
    floor: 1100,
    top: 1550,
    attribution: "Data: LMArena (lmarena-ai/leaderboard-dataset, CC-BY-4.0), https://arena.ai/leaderboard",
    note: "arena.ai answers scripts with a Cloudflare challenge and is never fetched. The public Hugging Face dataset (config text, split latest) is read through datasets-server.",
  },
  {
    id: "lmarena-text-coding",
    name: "LMArena text leaderboard, coding (Elo)",
    url: "https://huggingface.co/datasets/lmarena-ai/leaderboard-dataset",
    metric: "Arena rating (Elo)",
    kinds: ["arena_coding"],
    weight: 1,
    floor: 1100,
    top: 1600,
    attribution: "Data: LMArena (lmarena-ai/leaderboard-dataset, CC-BY-4.0), https://arena.ai/leaderboard",
    note: "Same dataset as the overall category (config text, split latest, category coding).",
  },
  {
    id: "hf-open-llm-leaderboard",
    name: "Hugging Face Open LLM Leaderboard v2 (average)",
    url: "https://huggingface.co/datasets/open-llm-leaderboard/contents",
    metric: "Average of 6 evaluations (0-100)",
    kinds: ["chat"],
    weight: 1,
    floor: 10,
    top: 50,
    attribution: "Data: Hugging Face Open LLM Leaderboard (open-llm-leaderboard/contents), https://huggingface.co/spaces/open-llm-leaderboard/open_llm_leaderboard",
    envKey: "HF_TOKEN",
    note: "Read through the Hugging Face datasets-server API (HF_TOKEN optional, raises the rate limit). Only rows of the model's own publisher count, so community fine-tunes never take a base model's name. The leaderboard was archived in 2025, so it lists open-weight models up to then.",
  },
  {
    id: "bridgebench-overall",
    name: "BridgeBench overall rating",
    url: "https://bridgebench.ai/leaderboard",
    metric: "BridgeBench rating (0-1000)",
    kinds: ["coding"],
    weight: 2,
    floor: 400,
    top: 800,
    attribution: "Data: BridgeBench, https://bridgebench.ai/leaderboard",
    envFile: "BRIDGEBENCH_EXPORT",
    note: "bridgebench.ai answers scripts with a Cloudflare challenge and publishes no API or dataset (checked 2026-12-14). Pass an export you saved yourself with --bridgebench-file (JSON or CSV with model and rating columns).",
  },
];

/** Weight of `source` inside `kind`, or 0 when the source does not feed that kind. */
export function weightOf(source, kind) {
  if (!source.kinds.includes(kind)) return 0;
  return source.weights?.[kind] ?? source.weight ?? 1;
}

// Leaderboard spellings that the generic normalizer cannot turn into a pool key.
const ALIASES = {
  "claude-4-5-opus": "claude-opus-4-5",
  "claude-4-opus": "claude-opus-4",
  "claude-4-sonnet": "claude-sonnet-4",
  "claude-4-1-opus": "claude-opus-4-1",
};

/** Normalizes a model name to the key the hub's `SmartAutoBenchmarks::key` produces. */
export function normalize(raw) {
  let name = raw.toLowerCase().trim();
  name = name.split("/").pop();
  name = name.replace(/\(.*?\)/g, "").replace(/,.*$/, "").trim().replace(/\s+/g, "-");
  const dot = name.indexOf(".");
  const dash = name.indexOf("-");
  if (dot > 0 && (dash < 0 || dot < dash) && /^[a-z]+$/.test(name.slice(0, dot))) {
    name = name.slice(dot + 1);
  }
  name = name.replace(/\./g, "-");
  for (;;) {
    const next = name
      .replace(/:free$/, "")
      .replace(/(-v?\d+)?:\d+$/, "")
      .replace(/-v\d+$/, "")
      .replace(/-\d{4}-\d{2}-\d{2}$/, "")
      .replace(/-\d{8}$/, "")
      .replace(/-(it|instruct|preview|latest|diff|free)$/, "");
    if (next === name) break;
    name = next;
  }
  return ALIASES[name] ?? name;
}

/** Best SWE-bench Verified score per model, from single-model mini-SWE-agent runs only. */
export function parseSweBench(json) {
  const board = json.leaderboards.find((entry) => entry.name === "Verified");
  const rows = [];
  for (const result of board?.results ?? []) {
    const tags = result.tags ?? [];
    const models = tags.filter((tag) => tag.startsWith("Model: "));
    if (models.length !== 1 || !tags.some((tag) => tag.startsWith("Mini: "))) continue;
    rows.push({ key: normalize(models[0].slice(7)), raw: result.resolved, label: result.name, date: result.date });
  }
  return rows;
}

/** Best Aider polyglot pass rate per model. Rows that combine two models are skipped. */
export function parseAider(yaml) {
  const rows = [];
  let row = null;
  const flush = () => {
    if (row?.model && !row.model.includes("+") && Number.isFinite(row.raw)) {
      rows.push({ key: normalize(row.model), raw: row.raw, label: row.model, date: row.date });
    }
  };
  for (const line of yaml.split("\n")) {
    if (line.startsWith("- ")) {
      flush();
      row = {};
    }
    const match = line.match(/^[- ] ?(model|pass_rate_2|date):\s*(.*)$/);
    if (!row || !match) continue;
    const value = match[2].trim().replace(/^['"]|['"]$/g, "");
    if (match[1] === "model") row.model = value;
    if (match[1] === "pass_rate_2") row.raw = Number(value);
    if (match[1] === "date") row.date = value;
  }
  flush();
  return rows;
}

/** Maps a raw leaderboard value to 0-10 between the source's floor and top, one decimal. */
export function scale(raw, { floor, top }) {
  const quality = (10 * (raw - floor)) / (top - floor);
  return Math.round(Math.min(10, Math.max(0, quality)) * 10) / 10;
}

/** AA free API page: `data[]` with `name` and `evaluations.artificial_analysis_intelligence_index`. */
export function parseArtificialAnalysis(json) {
  const rows = [];
  for (const model of json?.data ?? []) {
    const raw = model?.evaluations?.artificial_analysis_intelligence_index;
    if (typeof raw !== "number" || !model.name) continue;
    rows.push({ key: normalize(model.name), raw, label: model.name, date: model.release_date ?? "" });
  }
  return rows;
}

/** LMArena rows from datasets-server: only the rows of `category` count. */
export function parseArena(json, category = "overall") {
  const rows = [];
  for (const { row } of json?.rows ?? []) {
    if (row?.category !== category || typeof row.rating !== "number" || !row.model_name) continue;
    rows.push({ key: normalize(row.model_name), raw: row.rating, label: row.model_name, date: row.leaderboard_publish_date ?? "" });
  }
  return rows;
}

/** Publishers whose Open LLM Leaderboard rows name an official model. */
export const HF_OFFICIAL_ORGS = new Set(["meta-llama", "qwen", "google", "mistralai", "microsoft", "deepseek-ai", "01-ai", "tiiuae", "cohereforai", "ibm-granite", "nvidia", "allenai", "internlm", "thudm", "upstage"]);

/** Open LLM Leaderboard rows from datasets-server: `fullname` and `Average ⬆️`, official publishers only. */
export function parseHfOpenLlm(json) {
  const rows = [];
  for (const { row } of json?.rows ?? []) {
    const name = row?.fullname;
    const raw = row?.["Average ⬆️"];
    if (typeof name !== "string" || typeof raw !== "number") continue;
    if (!HF_OFFICIAL_ORGS.has(name.split("/")[0].toLowerCase())) continue;
    rows.push({ key: normalize(name), raw, label: name, date: row["Submission Date"] ?? "" });
  }
  return rows;
}

/** A user-saved BridgeBench export: a JSON array or CSV with `model` and `rating` (optional `date`). */
export function parseBridgeBench(text) {
  const trimmed = text.trim();
  let records;
  if (trimmed.startsWith("[") || trimmed.startsWith("{")) {
    const parsed = JSON.parse(trimmed);
    records = Array.isArray(parsed) ? parsed : (parsed.models ?? parsed.data ?? []);
  } else {
    const [header, ...lines] = trimmed.split(/\r?\n/).filter(Boolean);
    const columns = header.split(",").map((column) => column.trim().toLowerCase());
    records = lines.map((line) => Object.fromEntries(line.split(",").map((cell, index) => [columns[index], cell.trim()])));
  }
  const rows = [];
  for (const record of records) {
    const model = record.model ?? record.name;
    const raw = Number(record.rating ?? record.score ?? record.overall);
    if (!model || !Number.isFinite(raw)) continue;
    rows.push({ key: normalize(String(model)), raw, label: String(model), date: record.date ?? "" });
  }
  return rows;
}

const round1 = (value) => Math.round(value * 10) / 10;

/**
 * Merges each source's best row per key into one entry per model. `quality_by_kind` is the weighted
 * mean of the source qualities of a kind. `quality` is the coding value, or the chat value when the
 * model has no coding score. `statuses` maps a source id to `{ status, note }`; a source with no
 * rows is written as unavailable, never with invented scores.
 */
export function build(perSource, fetched, statuses = {}) {
  const models = new Map();
  for (const { source, rows } of perSource) {
    const best = new Map();
    for (const row of rows) {
      if (!(best.get(row.key)?.raw >= row.raw)) best.set(row.key, row);
    }
    for (const row of best.values()) {
      const entry = models.get(row.key) ?? { key: row.key, scores: [] };
      entry.scores.push({
        source: source.id,
        raw: row.raw,
        quality: scale(row.raw, source),
        label: row.label,
        date: String(row.date ?? ""),
        fetched: row.fetched ?? fetched,
      });
      models.set(row.key, entry);
    }
  }
  const byId = new Map(SOURCES.map((source) => [source.id, source]));
  const list = [...models.values()].map((entry) => {
    const quality_by_kind = {};
    for (const kind of ["coding", "chat", "arena_coding"]) {
      let total = 0;
      let weights = 0;
      for (const score of entry.scores) {
        const weight = weightOf(byId.get(score.source), kind);
        total += weight * score.quality;
        weights += weight;
      }
      if (weights > 0) quality_by_kind[kind] = round1(total / weights);
    }
    return { ...entry, quality: quality_by_kind.coding ?? quality_by_kind.chat, quality_by_kind };
  })
    // A model with an arena_coding score only would enter Smart Auto with quality 0, so it is left out.
    .filter((entry) => entry.quality !== undefined);
  list.sort((a, b) => a.key.localeCompare(b.key));
  return {
    generated: fetched,
    note: "Generated by scripts/fetch-benchmarks.mjs. Do not edit by hand. A source marked unavailable contributed no scores.",
    sources: SOURCES.map((source) => {
      const { id, name, url, metric, floor, top, kinds, attribution, terms } = source;
      const state = statuses[id] ?? { status: "ok" };
      return {
        id,
        name,
        url,
        metric,
        kinds,
        weights: Object.fromEntries(kinds.map((kind) => [kind, weightOf(source, kind)])),
        scale: `quality = clamp(10 * (value - ${floor}) / ${top - floor}, 0, 10)`,
        ...(attribution ? { attribution } : {}),
        ...(terms ? { terms } : {}),
        status: state.status,
        ...(state.note ? { note: state.note } : {}),
        fetched,
        ...(state.status === "ok" ? { last_ok: fetched } : state.last_ok ? { last_ok: state.last_ok } : {}),
      };
    }),
    models: list,
  };
}

async function getText(url, headers = {}) {
  const response = await fetch(url, { headers: { "user-agent": "llm-hub-benchmark-fetch/1.0", ...headers } });
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  return response.text();
}

/** Pages through a JSON API: `next(page)` returns the URL, `more(json)` says if another page exists. */
async function getPages(next, more, limit, headers) {
  const pages = [];
  for (let page = 1; page <= limit; page += 1) {
    const json = JSON.parse(await getText(next(page), headers));
    pages.push(json);
    if (!more(json)) break;
  }
  return pages;
}

const ARENA_FILTER = "https://datasets-server.huggingface.co/filter?dataset=lmarena-ai/leaderboard-dataset&config=text&split=latest";

const HF_ROWS = "https://datasets-server.huggingface.co/rows?dataset=open-llm-leaderboard/contents&config=default&split=train";

/** Every row of one LMArena text category. */
async function fetchArena(category) {
  const where = encodeURIComponent(`"category"='${category}'`);
  const pages = await getPages(
    (page) => `${ARENA_FILTER}&where=${where}&offset=${(page - 1) * 100}&length=100`,
    (json) => (json.rows?.length ?? 0) === 100,
    20,
  );
  return pages.flatMap((page) => parseArena(page, category));
}

/** The fetchers by source id. Each returns rows or throws; a throw marks the source unavailable. */
export const FETCHERS = {
  "swe-bench-verified-bash-only": async (source) => parseSweBench(JSON.parse(await getText(source.url))),
  "aider-polyglot": async (source) => parseAider(await getText(source.url)),
  "artificial-analysis-intelligence-index": async (source, options) => {
    const file = options.env[`${source.envKey}_FILE`];
    const key = options.env[source.envKey] ?? (file ? readFileSync(file, "utf8").trim() : "");
    if (!key) throw new Error(`needs a free key: set ${source.envKey} or ${source.envKey}_FILE (create one at https://artificialanalysis.ai/data-api)`);
    const pages = await getPages(
      (page) => `${source.url}?page=${page}`,
      (json) => json.pagination?.has_more === true,
      10,
      { "x-api-key": key },
    );
    return pages.flatMap(parseArtificialAnalysis);
  },
  "lmarena-text-overall": async () => fetchArena("overall"),
  "lmarena-text-coding": async () => fetchArena("coding"),
  "hf-open-llm-leaderboard": async (source, options) => {
    const token = options.env[source.envKey];
    const headers = token ? { authorization: `Bearer ${token}` } : {};
    const pages = await getPages(
      (page) => `${HF_ROWS}&offset=${(page - 1) * 100}&length=100`,
      (json) => (json.rows?.length ?? 0) === 100,
      80,
      headers,
    );
    return pages.flatMap(parseHfOpenLlm);
  },
  "bridgebench-overall": async (source, options) => {
    const file = options.bridgebenchFile ?? options.env[source.envFile];
    if (!file) throw new Error("no public feed: pass --bridgebench-file <export.json|csv>");
    return parseBridgeBench(readFileSync(file, "utf8"));
  },
};

/** Fetches every source. A failing source is recorded as unavailable, the others still count. */
export async function collect(options, fetchers = FETCHERS) {
  const perSource = [];
  const statuses = {};
  for (const source of SOURCES) {
    try {
      const rows = await fetchers[source.id](source, options);
      if (rows.length === 0) throw new Error("no rows");
      perSource.push({ source, rows });
      statuses[source.id] = { status: "ok" };
    } catch (error) {
      statuses[source.id] = { status: "unavailable", note: `${error.message}. ${source.note ?? ""}`.trim() };
    }
  }
  return { perSource, statuses };
}

/**
 * Keeps the last good scores of a source that failed now: its rows come back from `previous` (the
 * last written file) with their old fetch date, and its status becomes `stale` with the age.
 */
export function carryOver(previous, perSource, statuses) {
  const byId = new Map(SOURCES.map((source) => [source.id, source]));
  for (const [id, state] of Object.entries(statuses)) {
    if (state.status === "ok") continue;
    const rows = [];
    for (const model of previous?.models ?? []) {
      for (const score of model.scores ?? []) {
        if (score.source === id) rows.push({ key: model.key, raw: score.raw, label: score.label, date: score.date, fetched: score.fetched });
      }
    }
    if (rows.length === 0) continue;
    const last = previous.sources?.find((source) => source.id === id)?.last_ok ?? rows[0].fetched;
    perSource.push({ source: byId.get(id), rows });
    statuses[id] = { status: "stale", note: `kept the last good values from ${last}: ${state.note}`, last_ok: last };
  }
  return { perSource, statuses };
}

function option(argv, name) {
  const at = argv.indexOf(name);
  return at >= 0 ? argv[at + 1] : undefined;
}

async function main(argv) {
  const out = option(argv, "--out") ?? "data/model-benchmarks.json";
  const fetched = option(argv, "--date") ?? new Date().toISOString().slice(0, 10);
  const collected = await collect({ env: process.env, bridgebenchFile: option(argv, "--bridgebench-file") });
  let previous = null;
  try { previous = JSON.parse(readFileSync(out, "utf8")); } catch { previous = null; }
  const { perSource, statuses } = carryOver(previous, collected.perSource, collected.statuses);
  const data = build(perSource, fetched, statuses);
  writeFileSync(out, `${JSON.stringify(data, null, 2)}\n`);
  for (const [id, state] of Object.entries(statuses)) console.log(`${id}: ${state.status}${state.note ? ` (${state.note})` : ""}`);
  console.log(`wrote ${data.models.length} models to ${out}`);
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  main(process.argv.slice(2)).catch((error) => {
    console.error(error.message);
    process.exit(1);
  });
}
