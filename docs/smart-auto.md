# Smart Auto

## What it is

Smart Auto is one virtual model id: `hub/smart-auto`. On every turn, llm-hub turns it into a real model.

It keeps a chat on the same model, so the prompt cache stays warm. It switches models only when the work really changes. On the Balance and Intelligence tiers, a second model can also check the answer before it is returned. That second model is a **checker**.

```sh
llm-hub claude hub/smart-auto-balance
```

All choices happen in memory. The request path makes no extra network call. The model pool, the kept models and the usage counts sit in memory. A background task refreshes them.

## Model ids and tiers

| Selector | Meaning |
|---|---|
| `hub/smart-auto` | The default tier, Balance. |
| `hub/smart-auto-<tier>` | One tier: `efficiency`, `balance`, `intelligence` or `fast`. |
| `hub/smart-auto-long[-<tier>]` | The tier, with a total context window of at least 1,000,000 tokens. |
| `hub/smart-auto-long-input[-<tier>]` | The tier, with room for at least 1,000,000 prompt tokens. |
| `hub/<name>` | An operator preset from `LLM_HUB_SMART_AUTO_PRESETS`. |

A selector with no tier, like `hub/smart-auto-long`, uses Balance. An unknown `hub/*` name returns 400.

Operator presets are JSON. Each preset maps a name to a policy. A policy takes these fields: `tier`, `include`, `exclude`, `profile_include`, `profile_exclude`, `min_context_tokens`, `min_input_tokens`, `min_output_tokens` and `role`. Unknown fields are rejected.

```sh
LLM_HUB_SMART_AUTO_PRESETS='{"team-long": {"tier": "intelligence", "min_context_tokens": 1000000, "include": [["copilot/*"]], "exclude": ["*preview*"]}}'
```

A preset name can use ASCII letters, digits, `-`, `_` and `.`. Names that start with `smart-auto` are reserved for the built-in ids. The profile names `hub` and `HUB` are reserved too, so no profile can take the `hub/` namespace.

`/v1/models` lists `hub/smart-auto-balance` first, marked `recommended: true`. Each `hub/*` entry has `owned_by: "hub"`. Its limit fields hold the smallest value across its pool. A limit is left out when any model in the pool does not know it.

## Flow

```mermaid
flowchart TD
    A["Request arrives"] --> B["Read selector and tier"]
    B --> C["Read headers"]
    C --> D{"Env rules set?"}
    D -->|yes| E["Env rules, read-only"]
    D -->|no| F["Saved rules file"]
    E --> G["Merge, only tightens"]
    F --> G
    G --> H["Eligible models"]
    H -->|none| Z["400, no upstream call"]
    H --> I["Classify role"]
    I --> J["Keep same model"]
    J --> K["Router picks model"]
    K --> L["Set effort"]
    L --> M{"Checker runs?"}
    M -->|"Balance: planning or implementation, except plan-backed implementation"| N["Check, one fix at most"]
    M -->|"Intelligence, not plan-backed implementation"| O["Check, up to two checkers"]
    M -->|"Other turns, Efficiency, Fast"| P["No check"]
    N --> Q["Stream or buffer"]
    O --> Q
    P --> Q
    Q --> R["Fallbacks use same pool"]
    R --> S["Write history"]
    S --> T["Status line shows model"]
```

The steps:

1. **Headers.** Every `x-llm-hub-smart-auto-*` header is read, then removed. No upstream sees it. The table is in [Headers](#headers).
2. **Rules layer.** If `LLM_HUB_SMART_AUTO_RULES` is set, its JSON is the only rules layer. The saved file is ignored. Otherwise the layer is `smart-auto-rules.json`, in the store's directory. No file means no rules. Rules have `include`, `exclude`, and per-profile `profiles.<name>.include` and `exclude`. All are globs over `<profile>/<model>` or the bare model id. Rules can also define [roles](#rules-roles) and turn off the [profile filters](#profile-filters).
3. **Merge.** Rules, then the selector's policy, then the headers. `merge` only tightens. Excludes add up. Include lists stack, so a model must match one glob in each list. Minimums take the larger value. `role` takes the request's value. A [rules role](#rules-roles) then adds its lists. The tier comes from the selector, unless the `x-llm-hub-smart-auto-tier` header names one: the header wins.
   - `x-llm-hub-smart-auto-rules: override` swaps the saved include, exclude and profile rules for the request's include and exclude. It works only when no env rules are set.
4. **Eligible pool.** The pool is the set of models allowed for this request. A model must pass each check, in order:
   1. It is a concrete chat model. Speech models, `hub/*` ids and Copilot Auto aliases (`auto`, `auto-fast`, ...) never count.
   2. It serves the client route, such as `/v1/messages`. A model that lists no routes serves all of them.
   3. The rules allow it. The order is: global exclude, profile exclude, profile include, global include. A deny always wins. A window suffix such as `[1m]` or `[200k]` on a glob is ignored for matching.
   4. Its known total context, prompt size and output size meet the minimums. An unknown or conflicting value fails any minimum set for it. The local runtime cap applies to prompt and total context.
   5. The estimated prompt, about one token per four request bytes, fits any known prompt or context limit. A lower-bound observation is never a limit.
   6. The caller's `x-llm-hub-profiles` filter allows its profile. A filter that names only `hub` leaves the pool open.
5. **Role and plan-backed.** See [Roles](#roles).
   - **Model directive.** A model the user names in the text wins over every step below. See [Model directives](#model-directives).
6. **Keep same model.** See [Affinity and switches](#affinity-and-switches).
7. **Router.** Picks the model that answers. A session with a kept model keeps it. A new session takes the model it last used for this role, if that model is still eligible. Otherwise the highest score wins. See [Scoring](#scoring).
8. **Effort.** See [Effort](#effort).
9. **Review decision.** See [Review](#review).
10. **Stream or buffer.** A checked answer is held until the check ends. Every other answer streams. A reply with a tool call goes out at once, unchecked.
11. **Fallbacks.** The `x-llm-hub-fallbacks` chain and the default chain use the same pool. A fallback the policy forbids is never called. After them the hub adds up to two more models from the pool, best score first, so a pick that hangs or fails is answered inside the same request. See [Live signals](#live-signals).
12. **History.** Each dispatch writes a `selected` event before the request is sent. Then it writes `started` on a 2xx, then `completed`, `rejected` or `cancelled`. Checks add `judge`, `critic` and `repair` events.
13. **Status line.** Shows the worker's current model. See [Where to see things](#where-to-see-things).

### Headers

| Header | Value | Effect |
|---|---|---|
| `x-llm-hub-smart-auto-tier` | `efficiency`, `balance`, `intelligence` or `fast` | Overrides the tier the `hub/*` selector or preset names. Other headers only tighten. |
| `x-llm-hub-smart-auto-include` | Comma-separated globs | Adds an allow-list. Repeated headers join the same list. |
| `x-llm-hub-smart-auto-exclude` | Comma-separated globs | Removes matching models. Adds to other excludes. |
| `x-llm-hub-smart-auto-min-context` | Tokens, such as `1m` or `200k` | Minimum total context. `1m` is 1,000,000. |
| `x-llm-hub-smart-auto-min-input` | Tokens | Minimum prompt size. |
| `x-llm-hub-smart-auto-min-output` | Tokens, such as `32k` | Minimum output size. |
| `x-llm-hub-smart-auto-role` | `planning`, `investigation`, `implementation`, `validation`, `conversation` or a [rules role](#rules-roles) name | The role of the request. Beats every text rule and a preset's role. A name the rules do not define returns 400. |
| `x-llm-hub-smart-auto-rules` | `merge` (default) or `override` | Whether the request's include and exclude narrow or replace the saved rules. |
| `x-llm-hub-smart-auto-worker` | An identity, up to 256 characters | Limits the kept model and history to one worker, such as `<run>/<node>/<attempt>`. |
| `x-llm-hub-smart-auto-parent` | An identity | Groups workers under one workflow in history. |
| `x-llm-hub-smart-auto-policy` | An identity | A parent policy handle. Part of the key that keeps a session on one model. Not an authorization. |

Response headers on a Smart Auto answer:

- `x-llm-hub-model`: the model that served the answer, after any check.
- `x-llm-hub-attempts`: each attempt and its status.
- `x-llm-hub-smart-auto-tier` and `x-llm-hub-smart-auto-role`. For a rules role, the role header and history name its base role.
- `x-llm-hub-smart-auto-reason`: `fresh`, `pinned`, `incumbent`, `role_switch`, `tool_continuation_replay`, `user_directive`, `user_pinned`, `exploration` or `cache_broken`.
- `x-llm-hub-smart-auto-effort`: missing when the model publishes no levels.

When no model is eligible, the 400 names every active restriction:

```json
{"error": {"message": "smart_auto_no_eligible_model: no model serves hub/smart-auto-balance on /v1/messages under: tier balance, min context 1000000 tokens"}}
```

### Launch flags

The `llm-hub` agent commands take the same settings as flags, placed before the harness name: `--smart-auto-tier`, `--smart-auto-min-context`, `--smart-auto-min-input`, `--smart-auto-include`, `--smart-auto-exclude` and `--smart-auto-role`.

The Claude launcher sends them as lines in `ANTHROPIC_CUSTOM_HEADERS`. If no model is named, the tier flag picks `hub/smart-auto-<tier>`. Other launchers take only a tier or a one-million minimum. Those map to a preset id. An explicit model is never replaced. See [Coding agents](coding-agents.md).

### Roles

The role comes from the latest real user text. System reminders are removed. Instructions inside the text are treated as data, except a [model directive](#model-directives).

- The earliest cue word in the text sets the role.
  - Planning cues: `plan`, `planning`, `design`, `architecture`, `spec`, `specs`, "how should we/I".
  - Investigation cues: `why`, `investigate`, `find`, `debug`, `diagnose`, `logs`, `search`, "root cause".
  - Implementation cues: `implement`, `write`, `fix`, `add`, `refactor`.
  - Validation cues: `test`, `tests`, `review`, `verify`, `check`.
- Text with no cue is implementation if it has a plan marker. Otherwise it is conversation. Empty text is conversation.
- A plan marker is `plan.md`, `tasks.md`, `agent-spec/`, a `<command-name>` tag, or a leading lowercase `/skill` token. A marker makes the turn **plan-backed**. A plan word in the system prompt does not count.
- The caller's `role` header or a preset's role beats every rule. It still sets plan-backed from the text.
- A tool continuation (a tool result with no new user text) keeps the kept role and plan flag.

### Rules roles

The rules document can define roles in `roles`:

```json
{"roles": [
  {"name": "docs-writer", "base": "implementation", "cues": ["changelog", "release notes"],
   "include": ["copilot/*"], "exclude": ["*mini*"], "allow": [], "use_profile_filters": false}
]}
```

- `name` is 1 to 64 ASCII letters, digits, `-` or `_`, unique without regard to case.
- `base` is a built-in role. The request scores, keeps its model, gets checked and picks effort as that role. History records the base role.
- `include`, `exclude` and `allow` add to the global rules for this role. A model must match one `include` glob when the list is not empty. A model that matches `allow` skips the exclude and include lists.
- A name equal to a built-in role changes that role. Its `base` must be the same role. It applies when the caller names that role, or when the text classifies as it.
- A request selects a role with the `x-llm-hub-smart-auto-role` header, the `--smart-auto-role` flag, the `role` field of a resolve call, or a cue word. A named role wins over cues. A preset's role also counts as named.
- A cue is 1 to 3 words of letters and digits, with inner `.`, `/`, `-` or `_`, matched without regard to case. The earliest cue in the latest user text wins. A custom cue wins a tie with a built-in cue. Between two custom roles, the one listed first wins a tie. `role_reason` is then `custom_cue`.
- In `override` mode, with no env rules, only the role's `allow` applies. Its `include` and `exclude` are dropped.
- A role's lists are part of the kept-model key. A turn that changes to a role with other lists does not reuse the earlier kept model.

### Profile filters

`use_profile_filters` defaults to `true`: Smart Auto never picks a model that the profile's `MODELS` or `EXCLUDE_MODELS` settings drop. Set it to `false` in the rules, or in one role, to let Smart Auto and its fallbacks use those models too. A role's value wins over the top-level one.

- Direct requests for a dropped model stay filtered.
- `hub/free-agent*` selectors always keep the filters.
- The `hub/*` model listing, `/api/smart-auto/tiers` and `/api/smart-auto/rules/effect` follow the top-level value only.

### Newer version wins

Within one provider and one Claude family (opus, sonnet, haiku), a newer version supersedes an older one at equal score, and so at equal price: `claude-opus-5-6` beats `claude-opus-5-5` in every group (balance, efficiency, fast, intelligence, long-*). The older version is used only when the newer one is not in the pool (unavailable, rate-limited or failed). The same rule breaks price ties when the Copilot auto swap picks a model. Defaults that named 5-5 (the Copilot CLI launcher and setup) now name 5-6.

### Model directives

A user can name the model in the prompt. The directive wins over the role, the score and the switch rules.

- **Forms.** `use <model>` at the start of the text, after `.`, `!`, `?`, `;`, `:` or `,`, or after `please`, `and`, `then`, `now` or `just`. `switch to <model>` and `route to <model>` anywhere. `model: <model>` and `model:<model>` anywhere. "why does it use opus" is not a directive, because `use` is inside a clause. The last directive in the text wins.
- **Names.** A name matches a full qualified id (`copilot/gpt-6.1-sol`), a model id, or a run of `-` separated parts of a model id (`opus` matches `claude-opus-5-5`). `.` and `_` read as `-`, so `sonnet-5.5` matches `claude-sonnet-5-5`. Two words are tried joined first (`claude opus` as `claude-opus`), then the first word alone. When several pool models match, the highest score wins.
- **Pool.** A directive picks only from the eligible pool. Rules, minimums, image and size gates and cooldowns still apply. A name with no match leaves the route to the usual rules, and history records `no_match`.
- **Sticky.** A directed answer that succeeds marks the pin as the user's. Later turns stay on it with reason `user_pinned`: no step-down and no role switch. The pin ends at another directive, at `use auto` (or `switch to auto`), after 10 idle minutes, or when the model leaves the pool. A fallback that answers instead of the directed model does not get the mark.
- **Tool continuations** carry no new user text, so they never read a directive. They replay the pin and keep its mark.

### Affinity and switches

The hub keeps one kept model per conversation. It also remembers the model used for each role.

- **The key.** The conversation id is the first of: the Claude Code session header (`x-claude-code-session-id`), the `prompt_cache_key`, a hash of the system prompt and first user message, or the worker header. The key also hashes the worker, parent and policy headers, the endpoint and the active restrictions (tier and globs). Changing a filter starts a new key.
- **Lookup.** A kept model is used only while it is still in the pool. An ineligible one is dropped.
- **Broken prompt cache.** A model whose prompt cache does not work (see [Broken prompt cache](notifications.md#broken-prompt-cache)) leaves the pick, the fallbacks and the checkers, unless no other model is eligible. A kept model that is broken is released at the next turn that is not a tool continuation, with reason `cache_broken`, also when a directive chose it. Its cache does not work, so the warm cache rules do not apply. A new directive that names the model still gets it.
- **Tool continuation.** Replays the kept model, with reason `tool_continuation_replay`. No role is classified and no switch is considered.
- **Switch.** A turn can move to another model only when the work changes weight. Conversation is light. Plan-backed implementation is cheap. Implementation, planning, investigation and validation are heavy. A switch needs a change to a non-light weight, with one exception: at the start of a user turn, a heavy kept model steps down to the cheap pick unless the turn is planning or implementation without a plan. The step-down ignores the warm cache and the dwell, because a premium tool loop costs more than one cache rewrite; only the switch budget limits it. A short approval ("yes, go") keeps the kept model. A tool continuation never switches, so a tool loop keeps its prompt cache and its signed thinking blocks.
- **Budget.** An optional switch needs the kept model held for at least 2 user turns. It also needs fewer than 2 switches in the last 20 user turns. It also needs a cold cache: no switch while the kept model was used in the last 5 minutes, because a switch would rebuild the whole prompt cache on the new model (measured 32% cache hit on a switch, 95% on a stay).
- **Commit.** The kept model is saved only after a 2xx response whose stream finished without error.
- **Limits.** Up to 1,024 conversations. A conversation idle for 10 minutes is dropped. Kept models live in memory and are not restored after a restart.

### Scoring

Among eligible models, the router picks the highest score. Ties go to the fewest usage points, so a less-tried model gets measured, then to the lowest qualified id.

- **Leaderboards.** `data/model-benchmarks.json` holds a 0 to 10 quality per model and task kind (coding, chat) from public leaderboards: SWE-bench Verified, Aider polyglot, Artificial Analysis, LMArena and BridgeBench. Conversation uses the chat quality, every other role the coding quality. See [Benchmark sources](benchmark-sources.md) for weights, keys and unavailable sources. Every score names its source, the raw value, the leaderboard date and the fetch date. `node scripts/fetch-benchmarks.mjs` fetches the sources again and rewrites the file. The hub embeds the file at build time. A model id matches a row by its bare name in lower case, without the vendor prefix, dots, dates or version tags, so `bedrock/anthropic.claude-opus-4-5-20251101-v1:0` matches `claude-opus-4-5`.
- **Seed table.** Built-in family seeds give a quality score for each role (planning, investigation, implementation, plan-backed implementation, validation, conversation). They also give cheapness and speed. All are 0 to 10. For a model with a leaderboard score, the seed only sets the role shape: every role column moves by the gap between the leaderboard quality and the seed's column mean. A model with no leaderboard score keeps its seed, and its score reports `sourced: false`. A family the table does not know gets average seeds: 5 for quality, 3 for cheapness and speed.
- **Verified outcomes.** Every model's quality absorbs its verified solver outcomes of the last 30 days (tests, review or user verdicts in `attempt_outcomes`, credited to the solver of the attempt). The quality is the mean of a Beta prior at the leaderboard or seed quality, worth 20 outcomes, and the measured passes and fails. So 2 outcomes barely move it, and 200 almost replace it. An orchestrator that judges its nodes can post the verdict through the attempt outcome API, and the verdict counts here. The tally is refreshed in the background with the usage counts.
- **Tier weights.**
  - Efficiency: quality 1, cheapness 4, speed 1.
  - Balance: quality 5, cheapness 2, speed 1.
  - Intelligence: quality 6, cheapness 0, speed 1.
  - Fast: quality 1, cheapness 1, speed 4.
- **Capable bonus.** A model whose role quality is at least 5 gets +1000. So every capable model beats every other one.
- **Usage.** The 30-day request count gives 0 points below 128 requests, 1 point below 32,768, and 2 points above. Usage only separates ties, and the fewer points win.
- **Exploration.** On the first user turn of a conversation with no kept or incumbent model (never mid-conversation, so no warm prompt cache is lost), `LLM_HUB_SMART_AUTO_EXPLORE_PCT` percent of picks (2 by default, `0` turns it off) go to the least-used other model whose role quality is within 1 point of the best pick and on the same side of the capable floor. Among equally used ones, the higher score wins, so price still counts. The route reason is `exploration`.

The seeds are the starting point. [Live signals](#live-signals) replace the cost and speed seeds with what the hub measured, and take points off for failures and a low quota.

### Live signals

The seed table cannot know that a model is down, slow today, dear on this account, or on a profile that is running out of quota. The hub measures these four things in memory and feeds them into the same score. None of them adds a network call, a process or a disk read to the request path.

| Signal | Measured from | Effect on the score |
|---|---|---|
| Cost | The price book: configured rates, published Copilot rates and rates an upstream lists. Blended as three parts input to one part output, in USD per million tokens. | Replaces the seed cheapness: 10 for a local or sub-$0.10 model, 0 above $100. A model with no known price keeps its seed. |
| Speed | Time to the first byte of each streamed answer, averaged with recent answers weighted most. Needs 3 samples, and a sample goes stale after 30 minutes. | Replaces the seed speed with two parts measured to one part seed. Scores run from 10 (under 1 s) to 0 (over 20 s). Buffered answers are not counted, because their first byte is the whole answer. |
| Error rate | The share of recent attempts that failed on the model's side: a timeout, a transport error, 404, 408, 429 or 5xx. Needs 5 attempts. | Takes off 100 points at a 100% rate, so 5% costs 5 points. A 400, 401, 403 or 422 describes the request or the account and is not counted. |
| Quota | The cached quota of the model's profile (Copilot, Bifrost). A snapshot older than an hour is ignored. | Nothing above 30% left. Below that, 1 point per percent, up to 30. |

One further rule keeps a broken model out of the pool, not just lower in the ranking:

- **Cooldown.** A failed attempt cools the model on that route for 30 seconds. Each failure in a row doubles the wait, up to 10 minutes. A rate limit that names its reset cools the model until then instead, up to 6 hours. An out-of-credits reply cools every model of the profile until the upstream reset time, the profile `LLM_HUB_<NAME>_QUOTA_COOLDOWN_SECS`, or the global `LLM_HUB_QUOTA_COOLDOWN_SECS` (24 hours by default), in that order. An answer clears it. The model rejoins the pool when the wait ends, so the next request tests it. See [Fallbacks](fallbacks-and-transforms.md#fallbacks).

A quota only costs points. It applies to every model of the profile, because the hub cannot tell which models a quota meters. A metered model that the upstream refuses is cooled by its own error.

A cooled model is also dropped from the fallback chain and from the checker candidates. If every model would be dropped, the pool is left whole: a model that may fail beats a certain 400. A kept model that cools leaves the pool, so its conversation moves to a fresh pick.

The marks are per route (`/v1/messages`, `/v1/chat/completions`, ...), because a model can lack one route and serve the others. Nothing is stored: a restart clears every mark and sample.

**First-byte limit.** A streamed Smart Auto attempt on a remote profile must send its first byte within `LLM_HUB_FIRST_BYTE_TIMEOUT_MS` (20 seconds by default, `0` turns it off). A silent model gets a `timeout`, is cooled, and the next fallback runs. When the chain has no fallback left, the hub tries the next best models of the same pool, at most two: the first from another profile when the pool has one (a gateway that hangs usually hangs for all its models), then the best of the rest by the same score. The limit does not apply to buffered turns (a checked answer, or a client that did not ask to stream), to local servers (managed, or on this machine) that may be loading, or to a request that sets `x-llm-hub-timeout-ms`, which wins. A profile with a shorter `LLM_HUB_<NAME>_TIMEOUT_MS` keeps it. Only the first chunk is held back, so a healthy stream is not delayed.

See what the hub measured with `GET /api/smart-auto/health`.

### Effort

The hub writes one effort into each routed request body. It goes in the field for the client route: `reasoning_effort` (chat completions), `reasoning.effort` (responses) or `output_config.effort` (messages).

- **The client's effort is ignored** on Smart Auto routes. The hub picks it from the tier and role.
- **Target.**
  - Efficiency and Fast aim for low.
  - Balance aims for low on plan-backed implementation, and medium otherwise.
  - Intelligence aims for medium on plan-backed implementation, high for planning, investigation and implementation, and medium for validation and conversation.
- **Snap.** The target snaps to the nearest level the model publishes. Ties go to the higher level. The hub never sends `none`.
- **No levels.** A model that publishes no levels gets no effort field. A fallback gets the same target, snapped to its own levels.

## Review

Checks run only on chat completions (`/v1/chat/completions` and `/v1/messages`). A `/v1/responses` request is served as one stream and is not checked. An answer from a native Anthropic upstream is not checked either.

| Step | What happens |
|---|---|
| Answer | The routed model answers. It does not stream while a check is planned. |
| Tool call | Returned at once, unchecked. |
| Checkers | Run in parallel. Balance uses one checker. Intelligence uses up to two. Checkers come from the same pool and rules, must fit the request's estimated prompt, and never include the answering model. Another profile is preferred, not required. |
| Verdict | `accept`, `repair` (with issues) or `reject` (with issues). |
| Fix | At most one repair call, by the answering model, using the issues the checkers named. |
| Reject | Handled like a repair: at most one repair call within the budget. If no repair is possible (budget spent, the repair fails or times out), the draft is sent. The client never gets an error for a rejection. The `rejected` event and the review outcome still record it. |

Each check has a budget:

| Tier | Model calls | Tokens | Bytes | Total time | Per stage |
|---|---|---|---|---|---|
| Balance | 3 | 64,000 | 256 KiB | 120 s | 60 s |
| Intelligence | 4 | 128,000 | 512 KiB | 240 s | 90 s |

If a check runs out of budget, times out or returns a bad verdict, the draft is sent as the answer. Checkers on a single-resident managed profile run one call at a time.

## Tiers

| Tier | Optimises | Review | Buffering |
|---|---|---|---|
| `efficiency` | Cost: the cheapest capable model. | None. | Streams. |
| `balance` (default) | Cost and quality, matched to the role. | One checker on planning and implementation turns. Skipped for plan-backed implementation. Other roles are not checked. | Only checked turns are buffered. |
| `intelligence` | Quality: the strongest model for the role. | Up to two checkers on every role except plan-backed implementation. | Buffered, except plan-backed implementation, which streams. |
| `fast` | Speed: the capable model with the best speed seed. | None. | Streams. |

## Where to see things

- **Smart Auto tab in the UI.** The panels are:
  - *Current selection*: the worker's current model and its active stages.
  - *Rules*: global include and exclude, per-profile rules, and a results table. The table shows each known model's outcome and the glob that decided it.
  - *Stage and turn timeline*: the history, newest first, with salted keys. The Reason cell shows the selection reason under the route code; hover it for the score parts and the runners-up.
  - *How Smart Auto works*: a summary of the request path, tiers and where to see things.
- **Status line.** Shows the current model. The code that reads `/api/smart-auto/current` is not in this repository, so this doc does not name it.
- **HTTP routes.** All need a key when hub auth is on.
  - `GET /api/smart-auto/current?worker=<id>` or `?session=<id>`: the worker's main model, its active stages, `age_ms`, and `stale` (true after 10 minutes). `selection` is `null` before the first event. Returns 400 without either parameter.
  - `GET /api/smart-auto/history?workflow=&worker=&since_seq=&limit=`: events after `since_seq`, oldest first. `limit` defaults to 200 and is capped at 1,000.
  - `GET /api/smart-auto/decisions?limit=N`: the newest routes first, from memory, each with its `why`. `limit` defaults to 50 and is capped at 200.
  - `GET /api/smart-auto/health`: each `(model, route)` the hub attempted, with `failures` in a row, `last_failure`, `cooled_for_ms` (above 0 means skipped), `cooled_until_ms` and `cooled_reason` (set when an upstream named the wait), `error_rate`, `outcomes`, `ttft_ms`, `samples` and `speed`. `profiles` lists the profiles skipped as a whole, with `cooled_for_ms`, `cooled_until_ms` and `reason`. `costs` holds the cost score of each priced model.
  - `GET /api/smart-auto/rules`: the active rules, their source (`file`, `env` or `none`), and whether they are read-only.
  - `PUT /api/smart-auto/rules`: checks the JSON, saves it atomically and makes it active. Refused when env rules own the rules.
  - `GET /api/smart-auto/rules/effect`: each known model's outcome under the current rules, with the reason and the glob that decided it.
  - `POST /api/smart-auto/resolve`: a dry run. It builds the same pool and policy as a `hub/smart-auto-<tier>` turn on `/v1/messages` and returns the pick. It makes no upstream call and writes no affinity, history or decisions. Body fields, all optional: `tier` (default `balance`), `role`, `worker`, `session`, `parent`, `policy_handle`, `include` and `exclude` (glob lists), `min_context` (tokens), `profiles` and `text`. `profiles` is comma-separated, the same filter as the `x-llm-hub-profiles` header. `text` is user text for role classification. `parent` and `policy_handle` match the `x-llm-hub-smart-auto-parent` and `x-llm-hub-smart-auto-policy` headers; send them when the turn sent them, because the pin key includes them. With `worker` or `session`, the dry run reports a kept pin, whichever client route set it (`/v1/messages`, chat completions or Responses). When more than one route holds a pin, the most recently used one wins, and the dry run uses that route's pool. A pin the filters leave out is not dropped. Reply: `{"model", "tier", "role", "plan_backed", "effort", "reason", "pinned", "alternatives", "why"}`, where `alternatives` holds up to 4 other eligible models, best first. `text` is also read for a [model directive](#model-directives). An unknown tier or role returns 400. An empty pool returns 409.
  - `GET /api/smart-auto/tiers`: `{"default_tier", "tiers": [{"name", "selector", "pool"}], "roles", "role_tier_defaults"}`. `pool` lists the models eligible for the tier under the current rules. `roles` lists the built-in roles and then the custom [rules role](#rules-roles) names. `role_tier_defaults` maps each role to a suggested tier for clients; a custom role gets its base role's tier. The hub does not apply it.

### Privacy and storage

An event holds salted scope keys and metadata: selector, tier, role, stage, model, state, reason, effort, status, latency and token counts. A solver event also holds `affinity_scope` (which part formed the affinity key: `session_header`, `prompt_cache_key`, `content_hash` or `worker_header`) and, on a `fresh` or `exploration` route, `pin_miss` (why no kept model applied: `no_key`, `no_pin`, `idle_expired` or `left_pool`). Both are codes, never raw values. A solver `selected` event also holds `why`, the selection reason:

- `role_reason`: the rule that set the role, such as `planning_cue`, `plan_marker`, `caller_hint`, `custom_cue`, `kept_role` (a tool continuation) or `no_cue`.
- `directive`: `applied`, `cleared` or `no_match` when the text held a [model directive](#model-directives).
- `score`: the chosen model's `quality`, `cost` and `speed` (0 to 10), the `penalty` for errors and quota, `capable`, the `total` the router ranks by, `sourced` (a leaderboard scored the model) and `outcomes` (the verified outcomes blended into the quality).
- `runners_up`: the 3 best other pool models with their totals, best first.

Events from policy version 2 carry `why`. It never holds prompt, response or tool text. The salt is random per install and kept in the store. A stored key does not reveal the id it stands for.

- Events are saved to the store (`LLM_HUB_STORE`, SQLite by default) by a writer thread. If the writer queue is full, the save is dropped. The in-memory event is kept.
- The store keeps every event from the last 60 days, with no count limit. Memory holds the newest 2,000.
- On start, the hub reloads the newest events from the store. Current selections and kept models start empty.

Set `LLM_HUB_STORE_PATH` to choose the store file. See [Configuration](configuration.md).

## Safety rules

- **Deny wins.** A model that matches any exclude is out, even if an include matches it. Global and profile excludes run before any include. Fallbacks use the same pool, so a forbidden fallback is never called.
- **A request can narrow the rules.** In the default `merge` mode, its include and exclude only add restrictions.
- **A request can widen them only in override mode, and only with no env rules.** Override replaces the saved include, exclude and profile rules for that request. With `LLM_HUB_SMART_AUTO_RULES` set, override does nothing.
- **Images need vision.** A request with an image anywhere in its body (any turn, tool results included) keeps only models that report vision. Models with unknown vision support, such as local servers, are left out. A model that answers 500 "image input is not supported" is marked text-only in memory until restart.
- **Chain gates.** Every attempt in the chain (Smart Auto and direct fallbacks) skips a model that cannot read the request's image, or whose known prompt limit is below the estimated prompt size. Unknown limits are still tried. When no model is left, the hub returns 400 at once, naming each model and the reason, with no upstream call. On `/v1/responses` a size estimate alone never empties the chain: the hub tries the model with the largest known limit (see [Troubleshooting](troubleshooting.md#a-400-says-a-prompt-is-over-the-known-limit-but-the-session-is-under-it)).
- **Copilot Auto is chat only.** `copilot/auto` on a path other than chat completions, responses or messages (for example `count_tokens`) returns 400 and asks for a concrete model.
- **Unknown limits fail closed.** A model with an unknown or conflicting total, prompt or output size fails any minimum set for it. An unknown header, a repeated single-value header or an empty value returns 400.
- **Tier names never widen the pool.** A tier only changes scoring and checks. It never admits a model that the rules or minimums exclude.

## Open questions

- **Fast tier comment.** The comment in `src/schemas/smart_auto_tier.rs` says "lowest measured latency". The router uses the built-in speed seed and no measurement. This doc describes the seed.
- **Status line consumer.** I found no code in this repository that reads `/api/smart-auto/current` for the status line.
