# Quota detection

The hub learns the quota of each provider from the replies it already gets, and routes around a
limit before it hits it. Code: `src/services/quota.rs`.

## Windows

One window per (profile, key, model, unit, period): `limit`, `used`, `remaining`, `resets_at_ms`,
`confidence` (`published`, `header`, `inferred`, `unknown`). `model` is `*` for a limit that covers
the whole key. Windows are saved in `quota.json` beside the other store files and survive a restart.
`GET /api/free/status` lists them under `quota` (key number, model, `resets_in_s`, `blocked`).

## Sources

| Source | What it gives | Confidence |
|---|---|---|
| `x-ratelimit-{limit,remaining,reset}-{requests,tokens}` (OpenAI, Groq, Mistral) | both units | header |
| `anthropic-ratelimit-*` | requests, tokens, input tokens | header |
| `ratelimit-*`, `x-ratelimit-*` (OpenRouter, NVIDIA) | requests, reset in seconds or epoch | header |
| 429 body, Gemini | `RetryInfo.retryDelay`, `QuotaFailure.quotaId` (per day or minute, per model) | inferred |
| 429 body, Groq | `Limit N, Used N, Requested N`, "try again in 1.5s" | inferred |
| 413 body | the request is larger than the token limit | inferred |
| 402 or Z.ai 1113/1309/1310 | no balance, cooled one hour | inferred |
| Z.ai 1305, any bare 429 | `retry-after`, else one minute | inferred |
| Cohere trial key | "limited to N API calls / minute" or "/ month" | inferred |
| OpenRouter 429 | `error.metadata.headers.X-RateLimit-Reset` | inferred |
| OpenRouter `GET /key` (poll, `POST /api/free/quota/poll`, also on refresh) | credit limit, use, free tier 50 per day, rate limit | published |

Gemini has no usage endpoint, so its quota is inferred from errors, per model and per key.

## Routing

1. A model whose windows have no room (`remaining` below the cost, reset in the future) is skipped
   on every key. A model with another key that has room is still used.
2. The free groups keep their order: models of the same provider come before the next provider.
   A skipped model drops out, so the next model of the same provider is tried first, then the
   next provider. When every model is skipped the hub answers 429 with the earliest reset.
3. Inside an attempt chain the gate skips an exhausted model while another attempt follows, and
   sleeps when the wait is 3 s or less (token bucket smoothing). The last attempt is always sent.
4. The request cost is estimated as body bytes / 4 tokens.

## Live proof without abusing a provider

`PUT /api/free/quota/test-limit {"provider":"gemini","model":"x","per_minute":2}` caps one model.
After 2 requests the model is skipped until the minute ends. `per_minute: null` removes the cap.
