# Benchmark sources

Smart Auto and `llm-hub local recommend` rank models with `data/model-benchmarks.json`.
`node scripts/fetch-benchmarks.mjs` writes it. Every source has a `status` (`ok` or
`unavailable`) and a note. A source that cannot be fetched contributes no scores, and no score
is ever invented.

| Source | Link | Measures | Kind (weight) | How it is fetched |
|---|---|---|---|---|
| SWE-bench Verified (bash only) | <https://www.swebench.com> | Share of real GitHub issues a model resolves | coding (3) | public JSON on GitHub, no key |
| Aider polyglot | <https://aider.chat/docs/leaderboards/> | Share of 225 exercises in 6 languages solved with edits | coding (2) | public YAML on GitHub, no key |
| Artificial Analysis Intelligence Index | <https://artificialanalysis.ai/leaderboards/models> | Blend of 10 evaluations | coding (2), chat (1) | official free API, optional key |
| LMArena text, overall | <https://arena.ai/leaderboard> | Human preference votes (Elo rating) | chat (3) | public Hugging Face dataset, no key |
| LMArena text, coding | <https://arena.ai/leaderboard> | Human preference votes on coding prompts | arena_coding (1): local coding-agent picks only, never routing | public Hugging Face dataset, no key |
| Hugging Face Open LLM Leaderboard v2 | <https://huggingface.co/spaces/open-llm-leaderboard/open_llm_leaderboard> | Average of 6 evaluations | chat (1) | public Hugging Face dataset, optional `HF_TOKEN` |
| BridgeBench overall | <https://www.bridgebench.ai/leaderboard> | Coding benchmark rating | coding (2) | user export file |

## Fetch status

`status` and the fetch date of every source are in the `sources` array of
`data/model-benchmarks.json`. On 2026-12-14: SWE-bench, Aider and LMArena `ok`. Artificial
Analysis `unavailable` (needs a free key). BridgeBench `unavailable` (no public feed). Refresh with
`node scripts/fetch-benchmarks.mjs`, which rewrites the file and the statuses.

Scores are scaled to 0 to 10 per source, then averaged by weight per kind. A model's coding
quality feeds every Smart Auto role except conversation. Conversation uses the chat quality and
falls back to coding. A file without kinds counts as coding.

## Rankings API and page

`GET /api/rankings` joins the active table to the hub's model ids. Per model: each source score
scaled to 0..100 (quality x 10) with its source, metric, date and age in days, the composite (the
same weighted quality Smart Auto routes by, x 10) and the rank. It also lists every source with its
status and age, and `unmatched`: hub models no leaderboard row matched. A hub model matches by
`key` (the normalization below), then by the alias table in `src/services/rankings.rs`. The page is
Models > Rankings in the hub UI, with cards for the two optional keys (never their values).
`/api/rankings` reads the active file on every call, so a `PUT /api/benchmarks` shows there at
once. Routing still reads it at the next start.

When a source fails, the fetch script keeps the last good values from the previous file: the
source gets `status: "stale"`, a note with the date, and `last_ok`. The scores keep their old
`fetched` date, so their age shows. Refresh cadence: run the script weekly.

## Hugging Face Open LLM Leaderboard

Read from the dataset `open-llm-leaderboard/contents` through the datasets-server `/rows` API.
`HF_TOKEN` is optional. Only rows of the model's own publisher (meta-llama, Qwen, google, ...)
count, so a community fine-tune never takes a base model's name. The leaderboard was archived in
2025, so it covers open-weight models up to then.

## Artificial Analysis (optional key)

The site terms forbid scraping:

> use software or automated agents or scripts to ... strip, scrape, or mine data from the Site

So the fetcher uses only the official free API (`/api/v2/language/models/free`, 100 requests
per 24 hours, attribution required). Create a key at <https://artificialanalysis.ai/data-api>,
then set `ARTIFICIAL_ANALYSIS_API_KEY`, or `ARTIFICIAL_ANALYSIS_API_KEY_FILE` to a file that holds
it. Without a key the source is recorded as `unavailable: needs a free key`. Data from
Artificial Analysis is credited to <https://artificialanalysis.ai>. The API has no coding
index any more, so its Intelligence Index is used.

## LMArena

Licence: CC-BY-4.0, credit LMArena. Read from the public Hugging Face dataset `lmarena-ai/leaderboard-dataset` (CC-BY-4.0), config
`text`, split `latest`, categories `overall` and `coding`, through the datasets-server `/filter` API. The
arena site itself is never fetched.

## BridgeBench

bridgebench.ai blocks automated requests and publishes no API or dataset, so the source is
recorded as `unavailable: no public feed`. To include it, export the leaderboard yourself
to JSON or CSV with a model name and a rating per row, and pass it with
`--bridgebench-file <path>` or `BRIDGEBENCH_EXPORT=<path>`:

```csv
model,rating
claude-opus-4-5,78.2
```

## Free-model matching

A model id matches a row by its bare name. The `:free` and `-free` suffixes are dropped, so an
OpenRouter `:free` model shares the score of its paid twin.

## Replace the data at run time

The embedded file is the default. A hub reads `model-benchmarks.json` from its data directory
(`LLM_HUB_DATA_DIR`, or the file named by `LLM_HUB_BENCHMARKS_FILE`) once, at first use. The file
replaces the embedded data when it parses and at least one model carries a source and a fetch
date. Otherwise the hub keeps the embedded data.

- `GET /api/benchmarks` returns `{origin, generated, models}` for the running table. `origin` is `embedded` or `override`.
- `PUT /api/benchmarks` takes a file of the shape above, checks it and writes it to the data directory. The hub uses it after its next start. It answers 400 for text that is not JSON or holds no sourced model.

The agent-sandbox "Ranking data" card fetches the sources on the host, pushes the file here and
restarts the hub.
