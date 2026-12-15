# llm-hub

llm-hub is one local endpoint for all your LLM providers. It merges the model lists of any number
of OpenAI-compatible APIs into one `/v1/models` and routes each request by its prefix:
`groq/llama-3.3-70b-versatile` goes to the `groq` profile, `copilot/claude-opus-4-5` to Copilot.

![demo](docs/demo.gif)

[Watch as MP4](docs/demo.mp4) (smaller and sharper than the GIF).

## Quick start

1. Get the binary. Pick one way:

   ```sh
   # From source (binary at target/release/llm-hub)
   git clone https://github.com/barnuri/llm-hub && cd llm-hub
   cargo build --release

   # Install script, macOS and Linux
   curl -fsSL https://raw.githubusercontent.com/barnuri/llm-hub/master/scripts/install.sh | sh
   ```

   **Windows PowerShell 5.1 or 7:**

   ```powershell
   irm https://raw.githubusercontent.com/barnuri/llm-hub/master/scripts/install.ps1 | iex
   ```

   The command installs a Windows service (`llm-hub`) that runs as you and starts at boot. It asks for
   UAC approval and for your Windows password (hidden input, or set `LLM_HUB_SERVICE_PASSWORD`); pass
   `-ServiceSystem` to run as LocalSystem without a password. To install
   without starting a service or to select a settings folder, pass flags through a script block:

   ```powershell
   & ([scriptblock]::Create((irm https://raw.githubusercontent.com/barnuri/llm-hub/master/scripts/install.ps1))) -NoService -Dir C:\x
   ```

   To pass flags through `irm | iex`, set `LLM_HUB_INSTALL_ARGS`. The installer parses the value as
   command-line arguments and does not evaluate commands from it:

   ```powershell
   $env:LLM_HUB_INSTALL_ARGS = '-NoService -Dir "C:\llm hub"'
   irm https://raw.githubusercontent.com/barnuri/llm-hub/master/scripts/install.ps1 | iex
   ```

   See [Install](docs/service-and-updates.md#install) for offline, update and uninstall options.

2. Write a `.env` with one profile in the directory the hub will run from:

   ```sh
   mkdir -p ~/llm-hub && cd ~/llm-hub
   printf 'LLM_HUB_GROQ_BASE_URL=https://api.groq.com/openai/v1\nLLM_HUB_GROQ_API_KEY=gsk_...\n' > .env
   ```

   For Copilot, local models and other upstreams, see [Providers](docs/providers.md).

3. Install the hub as a background service, from the same directory:

   ```sh
   llm-hub service install
   ```

4. Open the UI at <http://127.0.0.1:8888>. The **Models** tab lists every model the hub can
   route to. The **Setup** tab generates client snippets.

5. Start a coding agent against the hub:

   ```sh
   llm-hub claude                               # Claude Code, default models
   llm-hub claude copilot/claude-opus-4-5       # Claude Code, one model for every role
   ```

## Scheduled cutoffs

Set `LLM_HUB_CUTOFFS` to comma-separated `<scope>@<time>` entries. The scope is `all` or a
provider/profile name. Time is host-local `HH:MM` or a startup-relative `+90m`/`+2h` value.

```sh
export LLM_HUB_CUTOFFS='copilot@01:55,all@+2h'
llm-hub cutoff add --scope copilot --at 01:55
llm-hub cutoff list
llm-hub cutoff remove cutoff-1
```

The same runtime state is available through `POST /api/cutoffs`, `GET /api/cutoffs`, and
`DELETE /api/cutoffs/{id}`. An active cutoff stays active after its scheduled time until removal.
It rejects matching new requests with HTTP 503, closes matching upstream streams, and does not
fall back to another provider. An `all` cutoff uses the existing graceful shutdown path.

## Harness commands

| Command | Harness | API it uses | Example |
|---|---|---|---|
| `llm-hub claude` | Claude Code (`claude`) | Anthropic Messages, `/v1/messages` | `llm-hub claude copilot/auto` |
| `llm-hub codex` | Codex CLI (`codex`) | OpenAI Responses, `/v1/responses` | `llm-hub codex openai/gpt-5 exec "fix the tests"` |
| `llm-hub opencode` | opencode (`opencode`) | OpenAI chat completions | `llm-hub opencode groq/llama-3.3-70b-versatile` |
| `llm-hub copilot-cli` | GitHub Copilot CLI (`copilot`) | OpenAI chat completions | `llm-hub copilot-cli copilot/gpt-4.1` |
| `llm-hub pi` | pi (`pi`) | OpenAI chat completions | `llm-hub pi copilot/claude-sonnet-4-5` |
| `llm-hub freehand` | Microsoft Freehand (`freehand`), frontier models only, no sandbox | OpenAI chat completions | `llm-hub freehand copilot/claude-opus-5-5 -p "fix the tests"` |
| `llm-hub grok` | Grok Build (`grok`) | OpenAI chat completions | `llm-hub grok -p "fix the tests"` |
| `llm-hub droid`, `qwen`, `kimi`, `crush`, `hermes`, `mini` | Factory Droid, Qwen Code, Kimi Code, Crush, Hermes Agent, mini-swe-agent | OpenAI-compatible, see [harnesses](docs/harnesses.md) | `llm-hub qwen -p "fix the tests"` |
| `llm-hub dsh` | DeepSeek Harness (`dsh`) | OpenAI-compatible, by `DEEPSEEK_BASE_URL` | `llm-hub dsh --profile headless --json "fix the tests"` |

See [Coding agents](docs/coding-agents.md) for what each command sets. `llm-hub setup <harness>`
writes the same hub settings into the harness's own user config, so the plain command (for example
`opencode`) uses the hub without `llm-hub` in front of it.

## API docs

The hub generates an OpenAPI 3.1 document from its handler code and serves it with an interactive
Swagger UI. The UI assets are embedded in the binary and need no network.

- OpenAPI JSON: <http://127.0.0.1:8888/openapi.json>
- Interactive docs: <http://127.0.0.1:8888/api-docs/>

Both follow the `/api/*` auth rule: when hub auth is on, send the key as
`Authorization: Bearer <key>` or `x-api-key: <key>`, for example
`curl -H "x-api-key: $KEY" http://127.0.0.1:8888/openapi.json`. A browser page load cannot send
that header, so with hub auth on, read the JSON with `curl` or use the docs UI with auth off.
`/docs` stays the dashboard.

`docs/openapi.json` is the committed copy. The `/v1/{path}` catch-all is documented as a
pass-through: its shapes belong to the upstream provider.

Regenerate it after you change a route, a handler's `#[utoipa::path]` or a request type:

```sh
UPDATE_OPENAPI=1 cargo test openapi_file
```

`cargo test` fails when `docs/openapi.json` differs from the code, and when a raw `.route(...)`
has no documented path. Validate the file offline with
`bunx @readme/openapi-parser validate docs/openapi.json` (OpenAPI 3.1 aware). A test runs the same
command when `bunx` is on PATH, and another asserts every `operationId` is unique.

## Documentation

- [Commands](docs/commands.md): every `llm-hub` command, including `help` and `serve`.
- [Providers](docs/providers.md): profiles, local models, managed commands and the copilot-api proxy.
- [GitHub Copilot](docs/github-copilot.md): native Copilot auth, model limits and the usage API.
- [Copilot Auto](docs/copilot-auto.md): how `copilot/auto` picks a model, and what hydra is.
- [Coding agents](docs/coding-agents.md): the five harness commands, their environment and a shell wrapper.
- [IDE setup](docs/ide/README.md): VS Code, JetBrains IDEs, Zed, Cursor and compatible extensions.
- [HTTP API](docs/http-api.md): routes, control headers and hub authentication. The generated spec is in [API docs](#api-docs).
- [Anthropic Messages](docs/anthropic-messages.md): the translated `/v1/messages` route and its limits.
- [Fallbacks and transforms](docs/fallbacks-and-transforms.md): fallback chains and request changes.
- [Media fallback](docs/media-fallback.md): images, audio and files as text for text-only models.
- [Local model tuner](docs/local-tuner.md): prefill speed of local models, the prefill guard and flag proposals.
- [Local benchmark](docs/bench.md): suites, keep-list formats, result schema and limits for `llm-hub local bench`.
- [Local models: known issues](docs/local-models.md): stream stalls, dense-model prefill limits and other measured local-model problems.
- [Notifications](docs/notifications.md): the inbox, desktop, webhook and command sinks, mutes and budget steps.

- [Usage and insights](docs/usage-and-insights.md): UI tabs, stats and model rankings.
- [Configuration](docs/configuration.md): every `LLM_HUB_*` variable.
- [Service and updates](docs/service-and-updates.md): install, the background service, Docker and updates.
- [Troubleshooting](docs/troubleshooting.md): common failures and their fixes.
- [Extensions](docs/extensions.md): extend llm-hub with a rules file or Rust code, and use it as a library.
- [Development](docs/development.md): build, test and reinstall from a checkout.
- [Subscriptions](docs/subscriptions.md): why llm-hub does not proxy Claude, ChatGPT or Cursor plans.

## License

MIT
