# Providers

A profile is one upstream. Its routing id is the profile name, and its models appear in
`/v1/models` as `<profile>/<model>`. Every per-profile variable is in
[Configuration](configuration.md#per-profile).

With `LLM_HUB_HEADLESS=true`, the hub reads profiles from the process environment only, since it
reads no `.env` file. Set every `LLM_HUB_<NAME>_*` variable in the environment.

## OpenAI-compatible profiles

Each `LLM_HUB_<NAME>_BASE_URL` makes one profile. `<NAME>` is the profile name in upper case,
with `-` written as `_`: profile `my-proxy` reads `LLM_HUB_MY_PROXY_BASE_URL`. Profiles found
this way get lower-case names. Set `LLM_HUB_PROFILES` to choose the order, load a subset, or keep
a dashed name.

```sh
LLM_HUB_OPENAI_BASE_URL=https://api.openai.com/v1
LLM_HUB_OPENAI_API_KEY=sk-...
LLM_HUB_GROQ_BASE_URL=https://api.groq.com/openai/v1
LLM_HUB_GROQ_API_KEY=gsk_...
```

[.env.example](../.env.example) has a full example.

If an upstream has no `/v1/models`, list its models in `LLM_HUB_<NAME>_MODELS`. Rule: a non-empty
`MODELS` list is always an allowlist, with exact ids or `*` globs (`*:free`, `*-free`), whether or
not the upstream has `/v1/models`. The hub answers 404 for any other model of the profile, on
every route, and Smart Auto and the groups never pick one. For example
`LLM_HUB_KILO_MODELS=kilo-auto/free,nvidia/nemotron-3-ultra-550b-a55b:free` hides Kilo's paid
catalog. Leave `MODELS` unset to route to every model the upstream lists. An upstream that
does not answer contributes its static list, or nothing, and the hub logs a warning.

## Free provider presets

The provider API and the Setup UI can add these presets by name:

| Provider | Base URL | Data policy | Known daily requests | Static model filter |
|---|---|---|---:|---|
| `cerebras` | `https://api.cerebras.ai/v1` | `no-train` | 14,400 | `llama-3.3-70b`, `qwen-3-32b` |
| `groq` | `https://api.groq.com/openai/v1` | `no-train` | not known | model discovery |
| `cloudflare` | `https://api.cloudflare.com/client/v4/accounts/{account_id}/ai/v1` | `no-train` | not known (10,000 neurons a day) | model discovery |
| `gemini` | `https://generativelanguage.googleapis.com/v1beta/openai` | `may-train` | not known | `*gemini-*` (chat models only; about 1M context, tool calling) |
| `nvidia` | `https://integrate.api.nvidia.com/v1` | `may-train` | not known (about 40 a minute) | model discovery |
| `zai` | `https://api.z.ai/api/paas/v4` | `no-train` | not known (about 1,000, check on the site) | `glm-4.7-flash`, `glm-4.5-flash`, `glm-4.6v-flash` (free models only; paid ids such as `glm-5` return code 1113, there is no package to activate; code 1305 means Z.ai is overloaded, retry later; the free models allow one request at a time) |
| `cohere` | `https://api.cohere.ai/compatibility/v1` | `may-train` | not known (trial: 1,000 calls a month, 20 a minute) | model discovery |
| `openrouter-free` | `https://openrouter.ai/api/v1` | `may-train` | 200 | `:free` |
| `mistral` | `https://api.mistral.ai/v1` | `may-train` | not known | model discovery |
| `zen` | `https://opencode.ai/zen/v1` | `no-train` | not known | model discovery |
| `kilo` | `https://api.kilo.ai/openai/v1` | `may-train` | not known | model discovery |
| `ovh` | `https://oai.endpoints.kepler.ai.cloud.ovh.net/v1` | `no-train` | not known (anonymous: 2 a minute per model) | `gpt-oss-120b`, `Qwen3.8-27B`, `Qwen3.6-27B`, `DeepSeek-V4.1-Flash-1017`, `Meta-Llama-3_3-70B-Instruct` |
| `regolo` | `https://api.regolo.ai/v1` | `no-train` | not known (30-day trial, 1M tokens a day) | `glm5.2`, `glm5.3`, `gpt-oss-120b`, `qwen3.8-27b`, `qwen3.5-122b`, `deepseek-v4.1-flash`, `mistral-small-4-119b`, `gemma4-31b` |
| `freeinference` | `https://freeinference.org/v1` | `may-train` | not known (capacity-dependent, renews 00:00 UTC) | model discovery |

A preset is off until it has a key: `POST /api/providers` returns 400 for a blank `api_key`, and no
preset ships with a key. `cloudflare` also needs `account_id` in the body (letters and digits only),
which the hub puts into the base URL.

Policies follow each vendor's own terms (read 2026-12-14). An unknown policy stays `may-train`.

- `cerebras`: no-train. The Terms of Service ("does not grant Cerebras the right to use Service
  Content for the purpose of training or fine-tuning models") and the privacy policy (no retention of
  inputs and outputs). The free tier is now a one-time $5 trial credit with a payment method, so the
  14,400 requests a day figure may no longer hold.
- `groq`: no-train. The Services Agreement bars training on Inputs and Outputs.
- `cloudflare`: no-train. The Workers AI data-usage page: "Cloudflare does not use Customer Content
  processed by Workers AI to train AI models."
- `gemini`: may-train. Google's terms for unpaid Gemini API use let Google improve its products
  with the content. The `free/auto` group tries Gemini first (big context) and falls back to the next
  provider on a 429; `free/private` never uses it.
- `nvidia`: may-train. API Trial Terms 3.3 collect content "to improve NVIDIA products and
  services, including AI models", and the terms allow testing only, not production.
- `zai`: no-train. Z.ai's privacy policy says it does not store prompts or outputs (check on the site). Only the free Flash models are named, the other GLM models are paid.
- `cohere`: may-train. The no-training promise covers paying customers only. A trial key allows 1,000 calls a month, so use it last.
- `kilo`: may-train. Kilo's docs say free models may route to providers that log prompts and use
  them to improve their services, and Kilo's catalog marks every free model `mayTrainOnYourPrompts`.
- `ovh`: no-train. OVHcloud: "Your data is never used to train our models" (ovhcloud.com AI Endpoints, read 2026-12-15). It needs no key: the hub sends no `Authorization` header when the key is empty, and OVH refuses a bearer on the anonymous lane. Anonymous capacity is 2 requests a minute per model, so it is a late source.
- `regolo`: no-train. Zero Data Retention and no training (regolo.ai/faq, 2026-12-15). The free trial lasts 30 days from signup (1M tokens a day, no card), then a paid plan is needed.
- `freeinference`: may-train. Terms of 2026-12-07: all prompts and responses may be logged and used for research. Experimental Harvard SEAS service, limits change with capacity.
- GitHub Models has no preset: GitHub retired it on 2026-07-30.

```sh
curl -X POST http://127.0.0.1:8888/api/providers \
  -H 'Content-Type: application/json' \
  -d '{"provider":"cerebras","api_key":"..."}'
```

The optional `name` field gives the profile another name. The response includes the preset name,
the saved profile name and its data policy. The hub writes the profile to `.env` and reloads the
configuration. The route returns 403 when configuration is read-only.

## Free provider status

`GET /api/free/status` lists every free preset with `configured`, `enabled`, `has_key`, `profile`,
`data_policy`, `state`, `remaining_requests`, `reset_at`, `cooled_until_ms`, `cooldown_reason`,
`known_requests_per_day` and the `models` the hub currently lists. `state` is `no_key`, `ready`,
`cooling`, `exhausted` or `unhealthy`. `groups` says whether `free/auto` and `free/private` have a
ready provider. `free/private` is ready only with a ready `no-train` provider, so a private task
waits when only `may-train` keys exist.

### Several keys per provider

A profile can hold up to 9 keys: `LLM_HUB_<NAME>_API_KEY`, then `LLM_HUB_<NAME>_API_KEY_2` to
`_9`. The hub sends each request with the next key in turn. A key that got 429 is skipped for 60
seconds. A key that got 401 or 403 is skipped until the hub restarts. A 2xx answer clears both.
When no key is ready, the hub uses the cooling key that ends first, so a request is never refused
by the pool itself. A rotation moves on with the next request: the request that got 429 is not
repeated with another key. A profile with one key skips the pool.

Each row of `/api/free/status` has `keys`: one entry per key with `index`, `last4`, `state`
(`ready`, `cooling` or `invalid`) and `cooling_seconds`. The key itself is never returned. The
provider `state` is `cooling` when every key cools and `unhealthy` when none is usable.

`POST /api/free/refresh` fetches every upstream model list again and returns the same body. Both
need the hub key when the hub has one.

## Free model groups

The hub advertises `free/auto` and `free/private` when at least one enabled provider profile is
eligible:

- `free/auto` includes every enabled provider preset profile.
- `free/private` includes only profiles tagged `no-train`.

A free group builds a fallback chain from models that the provider profiles advertise. It uses the
profile order and model order. A request to an unknown group returns 400. A group with no eligible
model returns 503.

A profile has a data policy of `no-train` or `may-train`. The hub treats a missing or unknown profile
policy as `may-train`. Send `X-LLM-Hub-Data-Policy: no-train` to filter the primary model and every
fallback. When no eligible model remains, the hub returns 503. The header is optional. Without it,
the hub applies normal fallback rules.

## Provider health

`GET /api/providers/health` returns cached provider rows. Each row includes the provider and profile
names, display name, enabled state, upstream health, data policy, remaining request or token quota,
reset time, cooldown and per-model error rate, cooldown and time to first token.

Quota values come from provider usage data when the hub has them. A preset can supply a known daily
request limit as a fallback. The route does not call an upstream provider.

## GitHub Copilot

A Copilot subscription can serve as a profile, so `copilot/<model>` appears in `/v1/models` and
works in fallback chains. Connect it in one of two ways:

- Native auth in the hub (recommended). See [GitHub Copilot](github-copilot.md).
- The [copilot-api](https://github.com/ericc-ch/copilot-api) proxy. See
  [Through copilot-api](#through-copilot-api).

The abuse-detection warning in [GitHub Copilot](github-copilot.md) applies to both ways.

## Local servers on demand

A profile can carry a `COMMAND` that the hub runs itself. A local OpenAI-compatible server
(whisper.cpp `whisper-server`, mlx-audio, a local vLLM) then runs only while you use it.

1. The first request to the profile starts the process. With `IDLE_SECS=0`, the hub starts it
   at boot instead, before the first models refresh. The hub waits until the host and port
   in `BASE_URL` accept connections. Concurrent requests share that start.
2. If something already listens on that port, the hub uses it and starts nothing.
3. If the process exits, the next request starts it again.
4. The hub stops the process after `IDLE_SECS` without requests (or `IDLE_MS`, which wins when set), when `COMMAND` changes or
4. The hub stops the process after `IDLE_SECS` without requests, when `COMMAND` changes or

   leaves `.env`, and when the hub shuts down. While it is stopped, the models list uses the
   profile's static `MODELS`, and the UI and `/api/profiles` (`"idle": true`) show it as idle.
5. A start that fails or times out fails that attempt like an unreachable upstream, so
   [fallbacks](fallbacks-and-transforms.md#fallbacks) still apply.

Rules for `COMMAND`:

- The hub runs the program directly, with no shell. It splits the value with POSIX shell quoting
  (Windows command-line rules on Windows). A leading `~/` expands to `$HOME`, or to
  `%USERPROFILE%` when `HOME` is not set.
- Quote the value in `.env`. The `.env` parser skips an unquoted value that has spaces.
- Write the same port in `COMMAND` and in `BASE_URL`.
- Set `MODELS` to keep the model in `/v1/models` while the process is stopped.
- Only the operator sets `COMMAND`. The admin API cannot set or write it.
- `GET /api/profiles` reports `managed` and `running` per profile, never the command.
- The process writes stdout and stderr to `logs/<profile>.log`.
- Under a service, add a `PATH` prefix. See [Service PATH](service-and-updates.md#service-path).

Example: local speech-to-text with whisper.cpp.

```sh
LLM_HUB_WHISPER_BASE_URL=http://127.0.0.1:11440/v1
LLM_HUB_WHISPER_MODELS=whisper-large-v3
LLM_HUB_WHISPER_COMMAND='/usr/bin/env PATH=/opt/homebrew/bin:/usr/bin:/bin whisper-server --model ~/models/whisper/ggml-large-v3.bin --host 127.0.0.1 --port 11440 --inference-path /v1/audio/transcriptions --convert --suppress-nst --beam-size 5'
LLM_HUB_WHISPER_IDLE_SECS=900
```

```sh
curl -F model=whisper/whisper-large-v3 -F file=@a.wav http://127.0.0.1:8888/v1/audio/transcriptions
```

`whisper-server --convert` runs `ffmpeg` from `PATH`. The hub buffers multipart bodies up to
25 MB so it can rewrite the `model` field on each attempt.

On Windows, whisper.cpp releases include `whisper-server.exe`, and `--convert` needs `ffmpeg` on
`PATH`. With Windows command-line rules, a backslash is literal, double quotes group a path with
spaces, and single quotes are plain text. Wrap the value in single quotes in `.env` so the `.env`
parser keeps the backslashes:

```sh
LLM_HUB_WHISPER_COMMAND='"C:\Program Files\whisper.cpp\whisper-server.exe" --model C:\models\ggml-large-v3.bin --host 127.0.0.1 --port 11440 --inference-path /v1/audio/transcriptions --convert'
```

## Through copilot-api

copilot-api is a local server that speaks the OpenAI API to Copilot. Log in once, then point a
plain profile at it:

```sh
npx copilot-api@latest auth   # one time. copilot-api stores its own token.
```

```sh
LLM_HUB_COPILOT_API_BASE_URL=http://127.0.0.1:4141/v1
LLM_HUB_COPILOT_API_COMMAND='/usr/bin/env PATH=/opt/homebrew/bin:/usr/bin:/bin npx copilot-api@latest start --port 4141'
LLM_HUB_COPILOT_API_START_TIMEOUT_SECS=180
LLM_HUB_COPILOT_API_MODELS=gpt-4.1,claude-sonnet-4.5
```

- `COMMAND` is optional. With it, the hub starts copilot-api on demand, as in
  [Local servers on demand](#local-servers-on-demand).
- The first `npx` run downloads the package, so give `START_TIMEOUT_SECS` extra time.
- Without `COMMAND`, run `npx copilot-api@latest start --port 4141` yourself.
- Profiles through copilot-api keep Copilot's dotted Claude ids, for example
  `copilot_api/claude-sonnet-4.5`.
- Use this proxy when native auth does not work for you. [Copilot Auto](copilot-auto.md) needs
  native auth, so a copilot-api profile has no `auto` model.

## Subscriptions

llm-hub does not proxy Claude Pro/Max, ChatGPT Plus/Pro or Cursor Pro plans. See
[Subscriptions](subscriptions.md).


## Model verification

The hub probes each candidate chat model of a keyed free provider with a 16-token request, after a key change and then daily. `GET /api/free/status` lists the result per model in `models_verified[]` (state, standing, latency_ms, tools, probed_at_ms, failures, quarantined_until_ms, detail). A row also carries `candidate_count`, `verified_count`, `verification` (`verified`, `unprobed`, `no_working_model`) and `reason`.

States: `works`, `balance` (402, or Z.ai code 1113), `not_entitled` (404), `auth`, `timeout` (over 45 s), `rate_limited`, `overloaded`, `error`. A model that failed 3 times in a row is quarantined for 24 hours. Free groups and smart-auto route only to verified models, and unprobed models rank low. A model without tool calling ranks last.

`POST /api/free/probe` with an optional `{"provider": "name"}` starts a forced pass in the background and returns 202.
