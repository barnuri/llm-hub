# Benchmark sources

Smart Auto and `llm-hub local recommend` rank models with `data/model-benchmarks.json`.
`node scripts/fetch-benchmarks.mjs` writes it. Every source has a `status` (`ok` or
`unavailable`) and a note. A source that cannot be fetched contributes no scores, and no score
is ever invented.

| Source | Kind | Weight | Access |
|---|---|---|---|
| SWE-bench Verified (bash only) | coding | 3 | public JSON, no key |
| Aider polyglot | coding | 2 | public YAML, no key |
| Artificial Analysis Intelligence Index | coding 2, chat 1 | | free API key (optional) |
| LMArena text, overall | chat | 3 | public dataset, no key |
| BridgeBench overall | coding | 2 | user export file |

Scores are scaled to 0 to 10 per source, then averaged by weight per kind. A model's coding
quality feeds every Smart Auto role except conversation. Conversation uses the chat quality and
falls back to coding. A file without kinds counts as coding.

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

Read from the public Hugging Face dataset `lmarena-ai/leaderboard-dataset` (CC-BY-4.0), config
`text`, split `latest`, category `overall`, through the datasets-server `/filter` API. The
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
