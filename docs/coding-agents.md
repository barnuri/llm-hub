# Coding agents

The hub can launch coding agents, also called harnesses, against its OpenAI-compatible endpoint.
The table of commands is in the [README](../README.md#harness-commands).

## Shared rules

- **Model argument.** The first argument is the model, unless it is empty or starts with `-`.
  The command passes every other argument to the harness unchanged. Give the model before a
  harness subcommand: `llm-hub codex <model> exec ...`. Without a model, `exec` is the model.
- **Hub address.** `LLM_HUB_URL` and `LLM_HUB_API_KEY` set the hub and its key. Their defaults
  are in [Configuration](configuration.md#harness-command-variables).
- **Health check.** The command calls `GET /healthz` with a 2 s timeout. If the hub does not
  answer, it prints `llm-hub <cmd>: llm-hub is not reachable at <url>` and exits 1.
- **Process.** On Unix the command replaces itself with the harness, so the harness owns the
  terminal and its signals. On Windows it waits for the harness and exits with its code. No
  shell runs in between.
- **Environment.** The harness inherits your environment. Set any other harness variable
  yourself, for example `COPILOT_OFFLINE`.
- **Headless hub.** A hub run with `LLM_HUB_HEADLESS=true` refuses config writes through its
  API (403). The launch commands and `llm-hub setup` still work against it, because they write
  only harness files, never the hub `.env`. See [Headless mode](http-api.md#headless-mode).
- **Smart Auto.** `--smart-auto-tier`, `--smart-auto-min-context`, `--smart-auto-min-input`,
  `--smart-auto-include`, `--smart-auto-exclude` and `--smart-auto-role` go before the harness
  name. Without a model, `llm-hub claude` uses `hub/smart-auto-balance`. See
  [Smart Auto](smart-auto.md#launch-flags).

## llm-hub claude

`llm-hub claude` sets:

| Variable | Value |
|---|---|
| `ANTHROPIC_BASE_URL` | the hub URL |
| `ANTHROPIC_AUTH_TOKEN` | the hub key |
| `ANTHROPIC_SERVER_NAME` | `llm-hub` |
| `CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY` | `1` |
| `CLAUDE_CODE_DISABLE_UNKNOWN_MODEL_WINDOW_ENFORCEMENT` | `1` |
| `ENABLE_TOOL_SEARCH` | `true` |
| `ANTHROPIC_MODEL`, `ANTHROPIC_DEFAULT_{OPUS,SONNET,HAIKU,FABLE}_MODEL`, `CLAUDE_CODE_SUBAGENT_MODEL` | the model, only when you give one |

It then runs `claude --settings <json> <args>`. The JSON comes from
`GET /api/claude-code/settings` (3 s timeout, sent with the hub key) and holds a `/model` picker
list of every hub model. When that call fails or returns nothing, the command leaves out
`--settings`.

The command never sets `CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS` or
`CLAUDE_CODE_AUTO_COMPACT_WINDOW`. See
[Troubleshooting](troubleshooting.md#claude-code-compacts-the-conversation-early).

How the `/model` picker fills:

- Gateway discovery reads `GET /v1/models` and times out after 3 s. The hub answers from its
  model cache and refreshes the cache in the background, so discovery does not wait on upstreams.
- Discovery keeps only ids that contain `claude` or `anthropic`. The `--settings` list adds
  every other hub model, including `copilot/auto`.
- Discovery needs a non-empty credential, so the commands send the default key `llm-hub` even
  while hub auth is off. With [hub auth](http-api.md#hub-authentication) on, set
  `LLM_HUB_API_KEY` to a real hub key.
- A discovered model can merge into its built-in alias row, for example `opus`.
- A model whose known window is 800k tokens or more (for example a GPT model at 922k) is listed
  twice: the bare id at 200k, and the id with `[1m]` at the upstream window. Pick the `[1m]` id for
  the long window. A model whose upstream lists no effort levels (for example on LLM-GW) gets the
  levels of the same model from another profile. Requests accept `[<n>k]` and `[<n>m]`
  suffixes (for example `[200k]`) to declare a window. The hub refuses an oversized prompt on the bare id of a 1M model at 200k.
  Claude Code sends a `[1m]` id as the bare id plus the `context-1m-<date>` beta, so the hub reads
  that beta as the 1M window too.

## llm-hub codex

`llm-hub codex` sets `LLM_HUB_API_KEY` and runs:

```sh
codex -c 'model_providers.llm_hub={name="llm-hub",base_url="<hub>/v1",env_key="LLM_HUB_API_KEY",wire_api="responses"}' \
      -c 'model_provider="llm_hub"' \
      [-c model="<model>"] [-c model_context_window=N -c model_max_output_tokens=M] <args>
```

`model_context_window` and `model_max_output_tokens` appear only when `/v1/models` reports a
window for the model. `M` is `min(N/4, 32768)`. Values set with `-c` also apply to subcommands
such as `exec`. The command never changes `~/.codex/config.toml`.

## llm-hub opencode

`llm-hub opencode` sets `LLM_HUB_API_KEY`, `OPENCODE_MODELS_URL` and `OPENCODE_CONFIG_CONTENT`. The config adds an
`llm-hub` provider (`@ai-sdk/openai-compatible`, base `<hub>/v1`,
`apiKey: "{env:LLM_HUB_API_KEY}"`). The provider lists every hub model with the fields the
hub knows:

- `name`: the hub's picker label, the same one Claude Code's `/model` shows (for example
  `claude-opus-5-5 · copilot · $4/$20` or `Smart Auto (Balance) (recommended)`).
- `limit`: context and output limits. Set `LLM_HUB_OPENCODE_CONTEXT_CAPS` or repeat
  `--context-cap <model id>=<tokens>` (also `--context-cap=<model id>=<tokens>`) to cap a model's
  catalog context window. Repeatable flags win for the same model. The output limit becomes
  `floor(capped context / 4)` only when it exceeds the capped context; the shared OpenCode service
  uses its own provider config, so it does not receive launcher-generated limits.
- `cost`: input, output and cache rates in USD per 1M tokens, so opencode reports the session cost.
- `attachment: true`: when the model takes images.

Set `LLM_HUB_OPENCODE_WINDOW_CAP` to a positive token count to cap the input window of models
whose context exceeds 800,000 tokens. This sets `limit.input` without reducing `limit.context`
or the output budget. A model id that ends in `[1m]` asks for the long window by name, so the cap
skips it: pick the `[1m]` variant to get the full window, the plain id to stay capped. Both the launcher and persistent setup apply it: they put the cap in the
catalog URL, `<hub>/api/opencode/window-cap/<tokens>`, so it needs no hub setting.

`--profiles` and the `--smart-auto-*` flags become provider `headers`, as with
`llm-hub claude`. The config sets `enabled_providers: ["llm-hub"]`, so the model picker lists hub
models only. With no model named, the command uses `hub/<tier>` (default
`hub/smart-auto-balance`). The config sets `model` and `small_model` to
`llm-hub/<model>`. The command passes only your arguments to `opencode`, after `--standalone`:
opencode 2 runs every TUI on one background service, which never reads the launcher's
`OPENCODE_CONFIG_CONTENT`, so the command starts a private server instead. Pass `--server <url>`
or `--standalone` yourself to replace it.

For `opencode run`, the launcher can reuse a shared service that already has a provider for
this hub. It passes `run -m <provider>/<model>`. Profile filters, non-tier Smart Auto flags,
or an explicit server keep the private-server path. TUI launches do not use `-m`.

Opencode 2.5 sends its session id in `x-session-id`, `x-session-affinity` and
`x-opencode-session` on every request, and the hub reads them (see
[Session sources](http-api.md#session-sources)), so Smart Auto keeps per-session state and the
status line reads `/api/smart-auto/current?session=<id>`. The optional server plugin
`~/.config/opencode/plugins/llm-hub-session.ts` adds `x-llm-hub-session-id: <opencode session
id>` to every `llm-hub` request, which the hub reads first. The hub never forwards that header
upstream.

## llm-hub copilot-cli

`llm-hub copilot-cli` sets `COPILOT_PROVIDER_BASE_URL=<hub>/v1`, `COPILOT_PROVIDER_TYPE=openai`
and `COPILOT_PROVIDER_API_KEY=<key>`. With a model, it also sets `COPILOT_MODEL`. When the hub
knows the model window, it sets `COPILOT_PROVIDER_MAX_OUTPUT_TOKENS` and
`COPILOT_PROVIDER_MAX_PROMPT_TOKENS` (the window minus the output). The command passes only your
arguments to `copilot`.

## llm-hub pi

`llm-hub pi` writes a built-in extension to `llm-hub/pi-extension.ts` in a cache directory. The
directory is the first of these that is set:

1. `$XDG_CACHE_HOME`
2. `%LOCALAPPDATA%`, on Windows only
3. `~/.cache`

The extension reads `/v1/models` and registers an `llm-hub` provider. The command sets
`LLM_HUB_URL` and `LLM_HUB_API_KEY`, then runs
`pi -e <extension> [--model llm-hub/<model>] <args>`.

## Other coding agents

The shared OpenAI launcher supports these harnesses:

| Command | Harness | Default executable | Default model behavior |
|---|---|---|---|
| `llm-hub aider` | Aider | `aider` | Uses the named model, or `hub/smart-auto-balance`. |
| `llm-hub goose` | Goose | `goose` | Sets an OpenAI provider through the Goose config for each run. |
| `llm-hub cline` | Cline CLI | `cline` | Passes the hub model and OpenAI-compatible endpoint. |
| `llm-hub kilo` | Kilo CLI | `kilo` | Passes the hub model and endpoint to the Kilo CLI. |
| `llm-hub freehand` | Microsoft Freehand | `freehand` | Passes `--provider openai-chat --api-base <hub>/v1 --api-key-env LLM_HUB_API_KEY --model <model>`; default `hub/smart-auto-balance`. A first argument that is a Freehand subcommand (`web`, `acp`, `login`, `sessions`, `skills`, `models`, `mcp`, `gc`) is passed through, not read as a model. |
| `llm-hub grok` | Grok Build | `grok` | Defines the hub as the `llm-hub` model through the inline `GROK_CONFIG` overlay and passes `--model llm-hub`. The key stays in `LLM_HUB_API_KEY`. |
| `llm-hub droid`, `qwen`, `kimi`, `crush`, `hermes`, `mini` | Factory Droid, Qwen Code, Kimi Code, Crush, Hermes Agent, mini-swe-agent | `droid`, `qwen`, `kimi`, `crush`, `hermes`, `mini` | Details, sources and status per harness: [harnesses.md](harnesses.md). `llm-hub unsetup <harness>` and `llm-hub setup status <harness>` work for these and for grok and dsh. |
| `llm-hub dsh` | DeepSeek Harness | `dsh` | Sets `DEEPSEEK_BASE_URL` and `DEEPSEEK_API_KEY`. `dsh` has no `--model` flag, so arguments pass through unchanged. |

The launcher supports Aider, Goose, Cline and Kilo. It sets the connection variables required by
the selected harness. The harness must already be installed and authenticated if it needs a
separate login. The launcher performs the shared health check before it starts the harness.

## Persistent setup: llm-hub setup

`llm-hub setup <aider|claude|cline|codex|goose|kilo|freehand|grok|dsh|droid|qwen|kimi|crush|hermes|mini|opencode|copilot-cli|pi> [--dry-run]` configures the harness,
so the plain command talks to the hub with no `llm-hub` in front. It reads the hub at
`LLM_HUB_URL` and `LLM_HUB_API_KEY`, like the launch commands, and stops when the hub does not
answer. It merges into an existing file and keeps keys it does not own, writes through a temp file
and a rename, and prints the path. A second run with the same hub changes nothing. `grok` and `dsh` edit text files, so they keep every other line and copy a file you already had to `<file>.llm-hub.bak` once. `--dry-run`
prints the content and writes nothing. The files hold the hub key in plain text.

| Harness | File | What it writes |
|---|---|---|
| `claude` | `$CLAUDE_CONFIG_DIR/settings.json`, else `~/.claude/settings.json` | The hub's `/api/claude-code/settings` body, and `env` with `ANTHROPIC_BASE_URL`, `ANTHROPIC_AUTH_TOKEN` and the other variables `llm-hub claude` sets. |
| `codex` | `$CODEX_HOME/config.toml`, else `~/.codex/config.toml` | `model_provider = "llm_hub"` and a `[model_providers.llm_hub]` table (`wire_api = "responses"`), each in a block marked `# >>> llm-hub`. A rerun replaces only those blocks and any top-level `model_provider` key. |
| `opencode` | `$XDG_CONFIG_HOME/opencode/`, else `~/.config/opencode/` | `env.OPENCODE_MODELS_URL` and `env.LLM_HUB_API_KEY` in the shared service's `service.json`, so the service loads the hub catalog. The catalog carries the models and the hub's `/v1` address, so `opencode.json` and `opencode.jsonc` need no `llm-hub` entry: setup removes the `provider.llm-hub` block that earlier versions wrote there and keeps every other setting, comment and symlink. |
| `grok` | `$GROK_HOME/config.toml`, else `~/.grok/config.toml` | A `[model.llm-hub]` table (`base_url`, `env_key = "LLM_HUB_API_KEY"`, `api_backend = "chat_completions"`) in a block marked `# >>> llm-hub`. The key is not written. |
| `dsh` | `$DSH_HOME/.env`, else `~/.dsh/.env` | `DEEPSEEK_BASE_URL` and `DEEPSEEK_API_KEY` in a block marked `# >>> llm-hub`. |
| `copilot-cli` | none | Copilot CLI takes its provider from the environment only. The command prints the `export` lines and writes nothing. |
| `aider` | none | Prints `OPENAI_BASE_URL` and `OPENAI_API_KEY` lines for your shell profile. |
| `goose` | none | Prints `GOOSE_PROVIDER__TYPE`, `GOOSE_PROVIDER__HOST`, `GOOSE_PROVIDER__API_KEY` and `GOOSE_MODEL` lines for your shell profile. |
| `cline` | `$CLINE_CONFIG_DIR/settings.json`, else `~/.config/cline/settings.json` | Hub endpoint, key and `hub/smart-auto-balance`. |
| `kilo` | `$XDG_CONFIG_HOME/kilo/kilo.jsonc`, else `~/.config/kilo/kilo.jsonc` | Hub provider with the endpoint and key. |
| `freehand` | `$FREEHAND_HOME/config.json`, else `~/.freehand/config.json` | `provider` `openai-chat`, `api_base` (hub `/v1`), `api_key_env` `LLM_HUB_API_KEY` and `model` `hub/smart-auto-balance`. Other keys stay. The old file is copied once to `config.json.llm-hub.bak` before the first change. The file names the key variable and never holds the key: export `LLM_HUB_API_KEY` yourself. |
| `pi` | `$PI_CODING_AGENT_DIR/models.json`, else `~/.pi/agent/models.json` | The `llm-hub` provider with every hub model, with the limits the launcher extension uses. |

For Aider and Goose, `--dry-run` prints the same environment setup as a normal run. Those commands
do not write a user config file.

Profile and Smart Auto flags do not apply: the files hold no per-run headers.
OpenCode setup accepts JSON with comments and trailing commas. Invalid configuration stays untouched.
OpenCode 2.4.3 or later reads the native catalog at
`<hub>/api/opencode/experimental/v2.0/api.json`. Its built-in models.dev loader owns caching
and refreshes about every five minutes. No catalog generator or startup plugin is needed.
Each model's API entry carries the hub's `/v1` address, built from the host the client used to
fetch the catalog (`X-Forwarded-Proto` sets the scheme behind a proxy). Pick a default model
with `model` in your own config, for example `llm-hub/hub/smart-auto-balance`.
Restart the shared OpenCode service once after setup to load the saved source.
Setup does not stop active sessions. Standalone launches through `llm-hub opencode` receive
the source in their environment; a plain `opencode --standalone` needs that variable exported.

The source replaces the built-in provider catalog with the hub's catalog. Other custom
providers configured in JSONC stay configured. The key stays in `service.json` (owner-only),
never in the catalog. OpenCode's catalog loader sends no authentication headers, so setup refuses
the change when the hub requires a key to fetch the catalog. It does not weaken hub authentication.

## Freehand: needs a frontier model

[Microsoft Freehand](https://github.com/microsoft/FreeHand) (MIT, `uv tool install freehand-ai`,
Python 3.10+; Linux, macOS, WSL2) is a harness with one bash tool and a model-managed context.
Sources read on 2026-12-15: the [docs site](https://microsoft.github.io/FreeHand/) and the repo's
`docs/usage.md` (headless `freehand -p`, `-c`, `--json`), `docs/config.md` (`~/.freehand/config.json`),
`docs/gateway.md`, `docs/acp.md`, `docs/container.md` and `docs/security.md`.

- The hub is the `openai-chat` provider (any OpenAI-compatible Chat Completions API). `llm-hub freehand`
  sets it per run, `llm-hub setup freehand` saves it.
- Freehand has **no sandbox and no approval prompt**: every command the model runs has your permissions.
  Run it inside a container for any repo you do not trust. `llm-hub freehand` prints this warning.
- Its authors say it pays off with frontier models and that weaker models do better in a traditional
  harness. Free hub models are weaker: pick a frontier model (for example `llm-hub freehand copilot/claude-opus-5-5`),
  not `hub/smart-auto-*` on a free chain.
- `llm-hub bench` does not include Freehand in its default harness set.
- Freehand sends no session id. To attribute a run, set its `api_base` to `<hub>/s/<session>/v1`, then read
  `GET /api/sessions/by-id/<session>`. See [Session sources](http-api.md#session-sources).

## A shell wrapper

A shell function can add your usual flags to every `llm-hub claude` run. This zsh or bash example keeps the
model first, so `llm-hub claude` still reads it as the model:

```sh
CLAUDE_SHARED_ARGS=(--permission-mode acceptEdits)

cLLMHub() {
    if [ -n "$1" ] && [ "${1#-}" = "$1" ]; then
        local model="$1"; shift
        llm-hub claude "$model" "${CLAUDE_SHARED_ARGS[@]}" "$@"
    else
        llm-hub claude "${CLAUDE_SHARED_ARGS[@]}" "$@"
    fi
}
```

`cLLMHub copilot/auto` starts Claude Code on Copilot Auto with the shared flags. `cLLMHub -c`
continues the last session on the default models.
