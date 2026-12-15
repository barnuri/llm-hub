# Harness support

Which coding-agent harnesses work with the hub, and which do not. Sources were read on 2026-12-15. The orch side is in orch-skill `docs/harness-support.md`.

`llm-hub setup <harness>` writes the harness config. `llm-hub <harness>` launches it against the hub. `llm-hub unsetup <harness>` removes only what setup wrote (the `# >>> llm-hub` block, the JSON entry, or the file llm-hub created) and `llm-hub setup status <harness>` prints `configured` or `not configured` with the path. Both work for grok, dsh, droid, qwen, kimi, crush, hermes and mini. Every write is idempotent, merges into the user file and copies it once to `<file>.llm-hub.bak`. There is no `doctor` command.

| Harness | `setup` | Launcher | Status | Config path and format | Source |
|---|---|---|---|---|---|
| Grok Build | yes | `llm-hub grok` | supported | `~/.grok/config.toml` (`$GROK_HOME`), `[model.llm-hub]`. Per-run overlay in `GROK_CONFIG`. | github.com/xai-org/grok-build, docs/user-guide/11-custom-models.md |
| DeepSeek Harness | yes | `llm-hub dsh` | partly: no `--model` flag, the model comes from the dsh profile | `~/.dsh/.env` (`$DSH_HOME`), `DEEPSEEK_BASE_URL` and `DEEPSEEK_API_KEY` | github.com/deepseek-ai/deepseek-harness, docs/user/guide/providers.md |
| Factory Droid | yes | `llm-hub droid` | supported | `~/.factory/settings.json`, one `customModels` entry (`provider: generic-chat-completion-api`, `apiKey: ${LLM_HUB_API_KEY}`). Pick `custom:llm-hub` with `/model`. | docs.factory.ai/cli/configuration/byok and /settings (2026-12-15) |
| Qwen Code | yes | `llm-hub qwen` | supported | `~/.qwen/settings.json` (`$QWEN_HOME`), `modelProviders.openai` entry with `envKey`. Launcher sets `OPENAI_BASE_URL`, `OPENAI_API_KEY`, `OPENAI_MODEL`. | github.com/QwenLM/qwen-code, docs/users/configuration/model-providers.md and settings.md (2026-12-15) |
| Kimi Code | yes | `llm-hub kimi` | partly: the docs do not say whether `api_key = ""` works without the `KIMI_API_KEY` override, so use the launcher or export it | `~/.kimi/config.toml` (`$KIMI_SHARE_DIR`), `[providers.llm-hub]` (`openai_legacy`) and `[models.llm-hub]`. `default_model` stays yours. | github.com/MoonshotAI/kimi-cli, docs/en/configuration/config-files.md, providers.md, env-vars.md (2026-12-15) |
| Crush | yes | `llm-hub crush` | partly: the docs name the global file two ways (`crushrc`, and a data-dir `crush.json`), setup writes `~/.config/crush/crush.json` | `providers.llm-hub` (`type: completions`, `api_key: $LLM_HUB_API_KEY`) | crush.charm.land/providers/custom and /configuration (2026-12-15) |
| Hermes Agent | yes | `llm-hub hermes` | partly: one `model:` key per YAML file, so an existing one is never edited and setup prints the block to merge | `~/.hermes/config.yaml` (`$HERMES_HOME`), `model:` with `provider: custom`, `base_url`, `key_env` (shown only as a comment in the docs) | hermes-agent.nousresearch.com/docs/integrations/providers (2026-12-15) |
| mini-swe-agent | yes | `llm-hub mini` | partly: the key variable (`OPENAI_API_KEY`) follows litellm naming, the docs show no recipe | own file `~/.config/mini-swe-agent/llm-hub.yaml` (`model_kwargs.api_base`, `custom_llm_provider: openai`), run with `mini -c`. Launcher sets `OPENAI_API_BASE`, `OPENAI_API_KEY`, `MSWEA_MODEL_NAME=openai/<model>`. | github.com/SWE-agent/mini-swe-agent, docs/models/quickstart.md and local_models.md (2026-12-15) |
| Amp | no | no | not supportable via llm-hub | Amp talks only to the Amp server (`AMP_API_KEY`, `amp login`). No custom model endpoint. | ampcode.com/docs/cli |
| Cursor | no | no | not supportable via llm-hub | Custom API keys cover named vendors in the IDE, with no base URL. `cursor-agent` has no endpoint setting. | cursor.com/docs/settings/api-keys |
| Gemini CLI | no | no | not supportable via llm-hub for now | Only `GOOGLE_GEMINI_BASE_URL`, which speaks the Gemini API (`/v1beta`). The hub has no such route. | google-gemini/gemini-cli docs |
| Antigravity | no | no | not supportable via llm-hub | No custom endpoint is documented. | antigravity docs (none found) |

The existing `aider`, `claude`, `cline`, `codex`, `goose`, `kilo`, `freehand`, `opencode`, `copilot-cli` and `pi` entries are in `docs/coding-agents.md`.

## Not added

These harnesses accept a custom OpenAI-compatible endpoint according to their docs but have no `setup` yet: Junie (`~/.junie/models/*.json`) and OpenHands (`LLM_*` with `--override-with-envs`). Roo Code CLI, Auggie, Warp and Muse Code showed no custom endpoint. orch runs them with the hub by env where the CLI reads env (see orch-skill `docs/harness-support.md`).

`llm-hub droid|qwen|kimi|crush|hermes|mini` have no headless recipe in `llm-hub bench` yet.
