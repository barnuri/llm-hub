# Usage and insights

The UI tabs are **Overview**, **Insights**, **Errors**, **Models**, **Stats**, **Copilot Auto**,
**Profiles**, **API keys** and **Setup**. Live stats are in memory. Usage history, errors and
insights need `LLM_HUB_PERSISTENT=true`.

Each request records its client from the User-Agent (plus a marker for Copilot CLI's
`x-initiator` header). The hub classifies it as `claude-code`, `claude-code-headless`,
`claude-agent-sdk`, `copilot-cli`, `opencode`, `cursor`, and others.

## Which failures count

Stats exclude these attempts from request counts, error counts, success rates and session figures:

- an attempt the hub retried on a fallback,
- entitlement failures, exhausted budgets or credits, quota and rate limits,
- confirmed invalid, unknown or retired models.

**Errors → Warnings** shows the last two categories. The Errors badge counts unsolved real errors today.
**Budget & credits** includes HTTP 402, explicit `budget_exceeded` messages and insufficient balances
that need a top-up or billing reset. **Quota & rate limits** includes ordinary HTTP 429 throttling.
**Unavailable** covers high demand, degraded functions and provider error responses on HTTP 404.
**Unsupported** covers models that require a non-empty tools array. Missing model functions and
plain page-not-found responses on upstream model calls are **Invalid models**.
OTLP uses `quota` for both budget and quota, plus `invalid_model`, `unavailable` and `unsupported`.
All warning outcomes have unset span status.
`/api/errors` returns `total_errors` (raw), `real_errors` (including solved), `open_errors` (unsolved real),
`recovered_errors` and `warning_errors`. Warnings sum `quota_errors`, `entitlement_errors`, `budget_errors`,
`unavailable_errors`, `unsupported_errors` and `invalid_model_errors`. SQLite counts the full window. The JSON store retains only 200 recent rows
for classification; its all-time raw total can include older attempts whose reasons are no longer available.

`reset_ms` is the provider's reset time in Unix milliseconds when available. A group shows the
newest sample's reset. The UI shows **Unknown** when the provider gave no usable hint. The hub
does not substitute its own routing cooldown. Usage and live rows report `failure_class` for failures.

The store still keeps these rows, and the **Errors** page lists them. The local tuner's advice and
compaction detection also still read them.

## Insights

The **Insights** tab ranks models by what happened through the hub: success rate, current
failure streak, time to first token, output speed, prompt-read speed, cache hits and the most
common failure reasons.

- Overall score = 60% reliability + 40% speed. Speed is relative to the fastest ranked model.
- A model gets a rank once it has `min_requests` calls in the window (default 5) and its newest
  3 calls did not all fail.
- The scores use routed request outcomes and metadata-only reports from native harnesses.
- A native report with the same trace id as a routed request enriches that request without counting
  its usage twice.

## Usage reports

A harness that bypasses the hub can post task usage to `POST /api/outcomes` after each task. The report
contains `source`, `harness`, `provider`, `model`, `tokens_in`, `tokens_out`, `cost_usd`, `duration_ms`,
`outcome`, `trace_id`, `data_policy` and `task_id`.

The endpoint stores metadata only. It rejects prompt text, response text and every other unknown field.
`source` is `hub` or `native`. `outcome` is `pass` or `fail`. Native rows appear beside hub-routed
rows in insights, and Smart Auto includes their pass and fail outcomes in model quality weights.

```sh
curl 'http://127.0.0.1:8888/api/insights?range=7d&min_requests=5'
curl 'http://127.0.0.1:8888/api/insights/pick?by=overall&profile=local'
```

- `range` is `1d`, `7d` (default), `30d` or `all`.
- `by` is `overall`, `stability`, `speed`, `ttft`, `decode` or `prefill`.
- `pick` returns the winner and the runners-up. It answers 404 when no model has a rank yet, so a
  script can fall back to a fixed model.
- `GET /api/insights/report` is the same data as one document for agents: a plain-language
  `summary`, every `pick`, `best_for` per use case, stats per harness, failure reasons and
  caveats.

Every list on the page shows its top three: the leaders, best free, best value, each use case and
the ranking. The full list is under All models.

- **Best free** ranks ranked models that run on a local profile. The hub prices them at zero.
- **Best value** ranks paid, ranked models by overall score per US cent per successful call.
  Cost comes from the price settings in [Pricing](configuration.md#pricing).

## Prompt-cache hit rates

The hub splits cached and uncached input for each request before it aggregates hit rates. This
handles providers that include cache reads in total input and providers that report them separately.
Stored request rows retain that split. Rows written before the split marker use the same per-row
provider-style fallback as live requests; the hub never infers the split from aggregate totals.

## Model details

Each model also carries:

- **Context window** from the model's local registry row or the upstream model list
  (`max_input_tokens` or `context_length`).
- **Use cases and summary** from the profile's model metadata. `best_for` picks the best-ranked
  model per use case, or the declared one when none has enough calls.
- **Harness stats.** `best_harness` is the harness with the highest success rate on that model,
  from at least 3 calls.

Prices for the cost estimate come from the `*_USD_PER_1M` and `MODEL_PRICES` variables. See
[Pricing](configuration.md#pricing).

The Copilot quota and Copilot Auto decisions have their own pages:
[Usage API](github-copilot.md#usage-api) and [Seeing the pick](copilot-auto.md#seeing-the-pick).

## Measuring a prompt-cache change

`scripts/cache-savings.mjs` compares the request log before and after a deploy time. It prices
each request with the hub's own `/v1/models` price cards, long-context tier included, and splits
keep-warm pings from user requests.

```sh
node scripts/cache-savings.mjs --cutover 2026-11-24T15:00:00Z --hours 24 --db llm-hub.db
```

- The before and after windows have the same length. Savings are per 1k user requests, so a
  change in traffic does not count as a saving.
- A switch is a request whose model differs from the last model of the same worker. Requests with
  no worker are not counted as switches.
- `--prices` takes a URL or a saved `/v1/models` file. `--json` prints the raw numbers.
