# HTTP API

The hub speaks OpenAI chat completions, OpenAI Responses and Anthropic Messages on one port. Any
OpenAI-compatible or Anthropic client works:

```python
from openai import OpenAI
client = OpenAI(base_url="http://127.0.0.1:8888/v1", api_key="unused")
client.chat.completions.create(model="groq/llama-3.3-70b-versatile", messages=[...])
```

## Routes

Routes marked "key" need a key only when [hub auth](#hub-authentication) is on.

| Method | Path | Purpose | Auth |
|---|---|---|---|
| GET | `/healthz` | Liveness. Returns `ok`. | none |
| GET | `/v1/models` | Merged model list, `<profile>/<model>` ids, plus model aliases marked `llm_hub_alias`. | key |
| GET | `/v1/models/{id}` | One model. Accepts a model alias. | key |
| POST | `/v1/chat/completions` | OpenAI chat completions, routed by model prefix. | key |
| POST | `/v1/responses` | OpenAI Responses, routed by model prefix. | key |
| POST | `/v1/messages` | Anthropic Messages. See [Anthropic Messages](anthropic-messages.md). | key |
| POST | `/v1/messages/count_tokens` | Token count. Native Copilot Claude models only. | key |
| any | `/v1/*` (other paths) | Forwarded to the profile the body's `model` names, for example `/v1/audio/transcriptions`. | key |
| any | `/s/{session}/v1/*` | Serves exactly like `/v1/*`, including `/v1/models`. `{session}` acts as the `x-llm-hub-session-id` header when the request has neither session header. 400 when `{session}` is not 1–128 ASCII letters, digits, `.`, `_` or `-`. See [Session sources](#session-sources). | key |
| GET | `/api/profiles` | Profiles, with `managed` and `running` flags. | key |
| POST | `/api/profiles` | Create or update a profile in `.env`. | key |
| DELETE | `/api/profiles/{name}` | Delete a profile from `.env`. | key |
| POST | `/api/profiles/{name}/test` | Test a profile's upstream. | key |
| POST | `/api/providers` | Add a provider preset. Body: `provider`, `api_key`, optional `name`. | key |
| POST | `/api/providers/{name}/test` | Test a saved provider profile. | key |
| GET | `/api/providers/health` | Cached provider health, quotas, cooldowns, data policy and per-model metrics. | key |
| POST | `/api/fallbacks` | Set the default fallback chain. See [Fallbacks](fallbacks-and-transforms.md#fallbacks). | key |
| POST | `/api/local/models/{profile}/{model}/gate` | Run one local model gate in the background. Body: optional `engine` (`llama` or `mistralrs`; defaults to the registry engine). Returns 202, or 409 while that model is running or gated. | key |
| GET | `/api/local/hardware` | CPU, GPU, RAM, free disk and local profiles of the hub machine. | key |
| GET | `/api/local/hf/search` | Hugging Face repositories. Query `q`, `format` (`gguf` or `mlx`). | key |
| GET | `/api/local/hf/files` | GGUF models of `repo`, a split model as one entry. | key |
| PUT | `/api/local/hf/token` | Keep a Hugging Face token in memory. Body: `token`; empty clears it. | key |
| GET, POST | `/api/local/downloads` | List or start a model download. See [Downloading models](local-models.md#downloading-models). | key |
| POST | `/api/local/downloads/{id}/pause`, `/resume` | Pause or resume a download. | key |
| DELETE | `/api/local/downloads/{id}` | Cancel a download and remove its partial files. | key |
| GET | `/api/local/recommend` | Local models that fit a machine, ranked. Query `ram_gb`, `vram_gb`, `disk_gb`, `cpus`, `limit`. See [Local recommender](local-recommend.md). | key |
| GET | `/api/local/gate` | Latest gate records from the tuner map, keyed by `profile/model/engine`. | key |
| GET | `/api/claude-code/settings` | `claude --settings` JSON with a picker entry for every hub model. | key |
| GET | `/api/copilot/usage` | Copilot quota. See [Usage API](github-copilot.md#usage-api). | key |
| GET | `/api/copilot/usage/history` | Stored quota readings and the daily burn. Query: `range` (`7d` default, `30d`). Needs the sqlite store. See [Usage API](github-copilot.md#usage-api). | key |
| GET | `/api/copilot/auto/decisions` | Recent Copilot Auto decisions. See [Seeing the pick](copilot-auto.md#seeing-the-pick). | key |
| GET | `/api/smart-auto/current` | A worker's current Smart Auto selection. Query: `worker` or `session`. See [Smart Auto](smart-auto.md#current-selection-and-history). | key |
| GET | `/api/smart-auto/history` | Smart Auto selection events after `since_seq`. Query: `workflow`, `worker`, `since_seq`, `limit`. See [Smart Auto](smart-auto.md#current-selection-and-history). | key |
| GET | `/api/smart-auto/decisions` | Recent Smart Auto routes. Query: `limit`. See [Smart Auto](smart-auto.md#current-selection-and-history). | key |
| GET | `/api/smart-auto/health` | What Smart Auto measured per model: failures, cooldown, error rate, speed, and the cost scores. See [Live signals](smart-auto.md#live-signals). | key |
| POST | `/api/outcomes` | Report metadata-only task usage and a `pass` or `fail` outcome. Native reports merge with routed rows that share `trace_id`. See [Usage reports](usage-and-insights.md#usage-reports). | key |
| GET | `/api/stats` | Request stats. Query: `range` (`live` default, `1d`, `7d`, `30d`, `all`), `profile`, `model`. Rows include `data_policy`, `served_provider`, `traceparent` and `task_id` when present. | key |
| GET | `/api/usage` | Usage history with costs. Needs persistence. | key |
| GET | `/api/live` | Server-sent events: one `data:` line per finished request, as a usage row, with a `: keep-alive` comment every 15 s. Keep-warm pings are skipped. | key |
| GET | `/api/errors` | Failed requests by `range` (default `7d`). Optional `category`: `errors`, `recovered`, `warnings`, `quota` (includes entitlement), `budget`, `invalid_model`, `unavailable` or `unsupported`. Filters apply before the 200 recent calls and 100 groups limits. Groups share a class and normalized signature. `sample_status` describes only the newest sample. Needs persistence. | key |
| POST | `/api/errors/resolve` | Mark failed requests solved or reopen them. Body: `ids`, `solved`. Needs the SQLite store. | key |
| POST | `/api/errors/resolve-group` | Mark a group solved (`solved: false` reopens). Body: `signature`, `class` (default `real`), `range` (default `7d`), `solved` (default `true`). Needs the SQLite store. | key |
| GET | `/api/notifications` | The notification inbox, newest first, and the pending count. Query: `include_muted=1` also lists muted ones. See [Notifications](notifications.md#http-api). | key |
| POST | `/api/notifications` | Post a notification. Body: `source`, `severity`, `title`, `body`, optional `kind`, `profile`, `model`. 60 per minute per source. A valid post within the limit answers 202 `{"disabled": true}` while notifications are off. | key |
| POST | `/api/notifications/{id}/approve` | Approve a pending tuner proposal: edit the model registry and run the apply command. See [Approval](local-tuner.md#approval). | key |
| POST | `/api/notifications/{id}/dismiss` | Dismiss a pending notification. | key |
| GET | `/api/notifications/mutes` | Mute rules, env rules first. | key |
| POST | `/api/notifications/mutes` | Add a mute rule. Body: `matcher`, `scope` (`all` or `sinks`), optional `until_ms`, `note`. | key |
| DELETE | `/api/notifications/mutes/{id}` | Delete a mute rule added in the UI or the API. An env rule answers 409. | key |
| GET | `/api/notifications/desktop` | Desktop popup status and the fix steps for this OS. | key |
| POST | `/api/notifications/desktop/test` | Send a test popup. | key |
| POST | `/api/notifications/desktop/confirm` | Record that the test popup showed. | key |
| POST | `/api/notifications/desktop/fix/{step_id}` | Run a runnable fix step, such as opening the OS notification settings. | key |
| GET | `/api/sessions` | Coding-agent sessions with cost. Query: `range` (`today`, `1d`, `7d` default, `30d`, `all`). Needs the sqlite store. | key |
| GET | `/api/sessions/{worker}` | One session by its worker key: `summary` (with `cost_usd`), prompt series, compactions, cache causes. Query: `range`. 404 when the range has no rows. | key |
| GET | `/api/sessions/by-id/{session}` | The same detail, by the raw session id the client sent. The hub derives the worker key from it. Query: `range`. 404 when the range has no rows. | key |
| GET | `/api/insights` | Model rankings. See [Insights](usage-and-insights.md#insights). | key |
| GET | `/api/insights/pick` | Best model. See [Insights](usage-and-insights.md#insights). | key |
| GET | `/api/insights/report` | Insights as one document for agents. | key |
| GET | `/api/keys` | List hub API keys. | key |
| POST | `/api/keys` | Create a hub API key. Returns it once. | key |
| DELETE | `/api/keys/{name}` | Delete a hub API key. | key |
| GET | `/api/aliases` | List model aliases with their targets and timestamps. | key |
| POST | `/api/aliases` | Create a model alias. Body: `name`, `target`. | key |
| PUT | `/api/aliases/{name}` | Change a model alias target. Body: `target`. | key |
| DELETE | `/api/aliases/{name}` | Delete a model alias. | key |
| POST | `/api/restart` | Restart the hub. A service manager restarts a service. A foreground run starts itself again. | key |
| GET | `/api/update` | Update status, including the last result, available changes, comparison URL and next scheduled check. | key |
| POST | `/api/update/check` | Check for an update and return status without installing it. | key |
| POST | `/api/update/install` | Check for and install an available update. Returns 403 when config writes are read-only. | key |
| POST | `/api/update/auto` | Set auto-update with `{"enabled": bool}`. | key |
| POST | `/api/update/schedule` | Set the update schedule with `{"schedule": string}`. Accepts a preset or five-field UTC cron expression. | key |
| GET | `/openapi.json` | Generated OpenAPI 3.1 document. See [API docs](../README.md#api-docs). | key |
| GET | `/api-docs/` | Interactive Swagger UI, assets embedded. | key |
| GET | any other path | The web UI. | none |

`POST /api/profiles`, `POST /api/providers`, `DELETE /api/profiles/{name}`, `POST /api/fallbacks`,
`POST /api/update/install`, `POST /api/update/auto` and `POST /api/update/schedule` fail while
`LLM_HUB_CONFIG_READONLY=true`. The `/api/update/auto` and `/api/update/schedule` writes also fail
when their process environment variables are set. `PUT /api/local/hf/token` and every
`POST` and `DELETE` under `/api/local/downloads` also fail then.

## Model aliases

An alias is a short name for a served model id, for example `opus` for
`anthropic/claude-opus-4.5`. Send the alias in the `model` field or path like a model id.

- A name is 1 to 64 characters of `A-Z`, `a-z`, `0-9`, `.`, `_` and `-`. It holds no `/`, so a
  valid name cannot shadow a real model id.
- A target must be a model id that `/v1/models` lists. The hub stores the concrete id, so a request
  resolves with one in-memory lookup.
- A target may name another alias. The hub follows the chain and stores the concrete id.
- The hub rejects a name that targets itself, a chain that loops, a name that a served model id
  already uses, and a target it does not serve. Each answers 400 with the reason. A duplicate
  name answers 409.
- Every request route resolves an alias before routing: chat completions, Responses, Messages, the
  other `/v1/*` paths, `/v1/models/{id}` and each fallback entry. The model allowlist
  (`?profiles=`), `exclude_models` and the quota rules apply to the target.
- A `[1m]` or `[200k]` suffix on an alias stays on the target, so `opus[1m]` resolves like the
  target with that window. It replaces a window suffix that the target already has.
- A request body over the body limit is streamed unchanged, so the hub rejects an alias there with
  400. Send the full `<profile>/<model>` id.
- `/v1/models` lists an alias only while its target is in the same list. The entry carries
  `"llm_hub_alias": true`, `"llm_hub_alias_target": "<target>"` and `"owned_by": "alias"`.
- Aliases live in the store and need `LLM_HUB_PERSISTENT=true`. With persistence off,
  `GET /api/aliases` reports `"persistent": false` and the other alias routes answer 400.

The Models page of the dashboard has an **Aliases** sub page that lists, adds, edits and deletes
aliases.

## Outcome reports

`POST /api/outcomes` accepts one task usage report. The body contains only metadata:

```json
{
  "source": "native",
  "harness": "opencode",
  "provider": "example",
  "model": "example/model",
  "tokens_in": 1200,
  "tokens_out": 300,
  "cost_usd": 0.0,
  "duration_ms": 45000,
  "outcome": "pass",
  "trace_id": "4bf92f3577b34da6a3ce929d0e0e4736",
  "data_policy": "no-train",
  "task_id": "task-42"
}
```

`source` is `hub` or `native` and defaults to `hub`. A native report requires `harness`, `provider`,
and `trace_id`. `outcome` is `pass` or `fail`. Reports with the same `trace_id` update one row.
Hub reports without `trace_id` update the row that has the same `task_id`, `model` and `source`.
This retry behavior prevents repeated reports from increasing pass or fail counts. Prompt and
response text fields are rejected.

## Request and response headers

| Header | Direction | Purpose |
|---|---|---|
| `X-LLM-Hub-Fallbacks` (alias `X-Fallbacks`) | request | Comma-separated fallback chain. See [Fallbacks](fallbacks-and-transforms.md#fallbacks). |
| `X-LLM-Hub-Timeout-Ms` | request | Time limit of each attempt, to the upstream's response headers. |
| `X-LLM-Hub-Deadline-Ms` | request | One time limit for the whole fallback chain. Past it, the hub skips the rest and answers 504. `0` turns `LLM_HUB_DEADLINE_MS` off. See [Fallbacks](fallbacks-and-transforms.md#fallbacks). |
| `X-LLM-Hub-Retry-On` | request | Statuses that trigger a retry, for example `429,503`. |
| `X-LLM-Hub-System-Prompt-Mode` | request | See [Request transforms](fallbacks-and-transforms.md#request-transforms). |
| `X-LLM-Hub-Reasoning-Strip` | request | See [Request transforms](fallbacks-and-transforms.md#request-transforms). |
| `X-LLM-Hub-Data-Policy` | request | Set to `no-train` to allow only matching provider profiles. The header is optional. The hub filters the primary and all fallbacks. |
| `traceparent` | request | A valid W3C trace context. Invalid values are not stored or forwarded. |
| `X-LLM-Hub-Task` | request | A task id made from 1–128 ASCII letters, digits, `.`, `_`, `-` or `/`. |
| `X-LLM-Hub-Model` | response | The model that served the request. |
| `X-LLM-Hub-Attempts` | response | Each attempt with its status. |
| `X-LLM-Hub-Transforms` | response | The transforms that fired. Absent when none fired. |
| `X-LLM-Hub-Auto-Pick`, `X-LLM-Hub-Auto-Reason` | response | See [Seeing the pick](copilot-auto.md#seeing-the-pick). |
| `X-LLM-Hub-Smart-Auto-*` | request and response | Smart Auto policy, worker identity and the route. Stripped before the upstream. See [Smart Auto](smart-auto.md#request-headers). |

The hub stores `traceparent` and `X-LLM-Hub-Task` with the request row. It does not forward either
header to the upstream. Request rows also record the serving provider's data policy and stable
provider name.

## Session sources

The hub names a request's session from the first source that has one. Request rows, session
insights and Smart Auto use it. Most harnesses need no setup, because they already send one of
these:

| Order | Source | Sent by |
|---|---|---|
| 1 | `x-llm-hub-session-id` header | The opencode `llm-hub-session` plugin, your own client |
| 2 | `x-claude-code-session-id` header | Claude Code |
| 3 | The `/s/<session>/v1/` path, see below | A client whose base URL you set per run |
| 4 | `x-session-id`, `x-session-affinity`, `x-opencode-session` headers | opencode, Kilo, Crush |
| 5 | `session-id`, `session_id` headers | Codex CLI, pi on the Responses API |
| 6 | `x-grok-session-id`, `x-grok-conv-id` headers | Grok Build |
| 7 | Body `session_id`, `prompt_cache_key`, `metadata.session_id` | Codex CLI, pi, Goose and Qwen Code on the Responses API |
| 8 | Body `metadata.user_id`, the session part | Claude Code (a JSON string with `session_id`, or `user_..._session_<id>`) |
| 9 | Body `user` | OpenAI clients that set it |

A value of 1-128 ASCII letters, digits, `.`, `_` or `-` is kept as sent. Any other value of up to
4096 bytes becomes `h-` and 32 hex characters of its SHA-256, so it still names one session.
Body fields are read from the JSON body the hub parses anyway. A body above the replay cap streams
through unparsed, so only headers name its session. The hub never forwards
`x-llm-hub-session-id` upstream. The other headers and body fields pass through unchanged.

### Sessions in the path

A client that cannot send custom headers, such as Freehand, can put its session in the base URL:
`http://127.0.0.1:8888/s/<session>/v1`. The hub serves `/s/<session>/v1/<path>` as
`/v1/<path>` and uses `<session>` as `x-llm-hub-session-id` when the request has neither
`x-llm-hub-session-id` nor `x-claude-code-session-id`. A static config file shares one path for
every run, so all its runs land in one session: set the path per run (a launcher or an
orchestrator), not in a saved setup.

Read a session's cost with `GET /api/sessions/by-id/<session>`: `summary.cost_usd`. The route
applies the same hash to an id outside the kept form.

## Provider setup responses

`POST /api/providers` returns:

```json
{"ok":true,"provider":"zen","profile":"private-zen","data_policy":"no-train"}
```

The preset names are `cerebras`, `openrouter-free`, `mistral`, `zen` and `kilo`. The `name` input
is optional. A missing or unknown provider policy reads as `may-train`.

`POST /api/providers/{name}/test` uses the existing profile test route. Its result contains `ok`,
`status`, `latency_ms` and model details when the upstream answered.

`GET /api/providers/health` returns an object with a `providers` array. Each provider row has:

```json
{
  "name": "zen",
  "profile": "private-zen",
  "display_name": "OpenCode Zen",
  "enabled": true,
  "healthy": true,
  "data_policy": "no-train",
  "remaining_requests": null,
  "remaining_tokens": null,
  "reset_at": null,
  "cooled_for_ms": 0,
  "cooled_until_ms": null,
  "cooldown_reason": null,
  "models": []
}
```

## Task outcomes

`POST /api/outcomes` records a pass or failure for one task and model:

```json
{"task_id":"issue-42","model":"profile/model","passed":true}
```

A task id can contain 1–128 ASCII letters, digits, `.`, `_`, `-` or `/`. The model must match a
known model id. A later report updates the stored pass or fail count. Smart Auto uses these counts
when it selects the model for the same task id.

## Headless mode

`LLM_HUB_HEADLESS=true` (also `1`, `yes`, `on`) runs the hub on its process environment alone:

- It reads no `.env` file and watches none. Set every variable in the environment.
- Config writes return 403 (`error.type` `read_only_error`). This covers profiles, fallbacks, keys
  and the other `/api/*` settings routes.
- The Copilot business account detection stays in memory and is not saved.

The Docker image sets `LLM_HUB_HEADLESS=true` and `LLM_HUB_CONFIG_READONLY=true`. Use headless
mode for containers and other deploys with no writable `.env`.

## Hub authentication

Hub auth is off until you set `LLM_HUB_MASTER_KEY` or create a hub API key in the **API keys**
tab. Hub API keys need `LLM_HUB_PERSISTENT=true`. The hub shows a new key once and stores only
its hash.

- While hub auth is off, the hub ignores the client key and sends each profile's own key
  upstream.
- When auth is on, every `/v1/*` and `/api/*` route, plus `/openapi.json` and `/api-docs/`, needs the master key or an enabled hub key,
  as `Authorization: Bearer <key>` or `x-api-key: <key>`.
- `/healthz` and the UI files never need a key.
