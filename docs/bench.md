# Local benchmark

`llm-hub local bench` measures models served by the hub's managed local pool. Start the hub and make
sure every model you intend to test appears in `GET /v1/models`, then run one model row at a time:

```sh
llm-hub local bench --keep-list keep-list.txt --out bench-results
```

The command uses the hub URL and credentials configured for the normal hub client. By default, it
runs every suite against every valid model in the keep list and writes results under
`bench-results/`.

## Options

| Option | Effect |
|---|---|
| `--keep-list <path>` | Required text or JSON keep list. |
| `--suite <list>` | Comma-separated suites to run: `speed`, `checks`, `generic`, or `harness`. Defaults to all four. |
| `--model <id>` | Run only this `local/...` model from the keep list. |
| `--harness <list>` | Comma-separated harnesses to run: `claude`, `codex`, `opencode`, `copilot-cli`, or `pi`. Defaults to all five. |
| `--out <dir>` | Output directory. Defaults to `bench-results`. |
| `--timeout <s>` | Lower the request and harness time caps. Values above the built-in caps are clamped. |
| `--resume` | Load an existing `results.json` and skip completed pass, fail, and skipped cases. |

Repeat `--suite` or `--harness` to add values. Duplicate values are ignored. The command checks hub
reachability and refuses a selected model that is not a `local/` row currently advertised by the hub.
A row lock in `<out-dir>/.locks/` prevents another bench process from running the same model at the
same time.

## Keep-list formats

A text keep list contains one `local/<id>` per line. Blank lines and `#` comments are ignored:

```text
# Small model first
local/m
local/big
```

A JSON keep list is an array of objects with a `hub_model` field:

```json
[
  { "hub_model": "local/m" },
  { "hub_model": "local/big" }
]
```

Only the model field is required by the bench. Other object fields are accepted and ignored. The
command preserves the list order but removes duplicate model ids.

## Suites

| Suite | Cases | Main output |
|---|---|---|
| `speed` | 1k, 10k, and 20k prompt-token runs, plus a repeated 10k prompt | Time to first token, prefill tokens/s, decode tokens/s, and prompt-cache hit rate. |
| `checks` | Tool call and concurrency | Tool-call correctness, successful request count, concurrency count, and wall time. |
| `generic` | CSV arithmetic, date reasoning, JSON extraction, and a short code fix | Deterministic pass/fail results for the built-in public task set. |
| `harness` | One isolated coding task for each selected harness | Harness task status, elapsed time, grader output, and protected-file checks. Missing harness executables produce skipped cases. |

The speed suite sends streamed chat requests to the hub. The cache-hit metric prefers
`usage.prompt_tokens_details.cached_tokens`; it uses the repeated-prompt TTFT ratio when that field
is absent. The generic suite scores model output with fixed Rust graders rather than another model.

## Output

The command writes these files after each completed suite and at the end of the run:

- `<out-dir>/results.json`: a JSON array containing every result record accumulated so far.
- `<out-dir>/report.md`: a Markdown summary of the final records.
- `<out-dir>/.locks/`: temporary per-model lock files removed when each row finishes.

Each `results.json` item has this schema:

```json
{
  "schema": 1,
  "model": "local/m",
  "suite": "checks",
  "case": "tool-call",
  "status": "pass",
  "metrics": {},
  "started_at": "2026-11-30T12:00:00Z",
  "wall_s": 1.25,
  "detail": ""
}
```

`schema` is the result schema version. `suite` is one of `speed`, `checks`, `generic`, or `harness`.
`status` is one of `pass`, `fail`, `timeout`, `skipped`, or `error`. `metrics` contains numeric and
structured values specific to the case. `started_at` is the UTC ISO 8601 start time, `wall_s` is
elapsed wall time, and `detail` explains the outcome when needed.

## Limits

The tool clamps every limit to a built-in upper bound:

| Limit | Cap |
|---|---|
| Normal request timeout | 300 seconds |
| Harness task timeout | 900 seconds |
| Concurrent requests in the checks suite | 4 |

`--timeout` can lower the normal request cap. It is also applied to the harness cap, so a timeout of
120 seconds gives each request and harness task at most 120 seconds. It cannot raise either cap, and
callers cannot increase the concurrency cap.

The runner executes model rows sequentially. Within the checks suite, the concurrency case is the only
part that intentionally sends multiple requests in parallel.
