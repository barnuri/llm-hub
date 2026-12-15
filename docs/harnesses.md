# Harness support

Which coding-agent harnesses work with the hub, and which do not. Sources were read on 2026-12-15. The orch side is in orch-skill `docs/harness-support.md`.

`llm-hub setup <harness>` writes the harness config. `llm-hub <harness>` launches it against the hub. There is no `unsetup`, `status` or `doctor` command for any harness yet. To undo `grok` or `dsh`, delete the `# >>> llm-hub` block (or restore `<file>.llm-hub.bak`).

| Harness | `setup` | Launcher | Status | Config path and format | Source |
|---|---|---|---|---|---|
| Grok Build | yes | `llm-hub grok` | supported | `~/.grok/config.toml` (`$GROK_HOME`), `[model.llm-hub]`. Per-run overlay in `GROK_CONFIG`. | github.com/xai-org/grok-build, docs/user-guide/11-custom-models.md |
| DeepSeek Harness | yes | `llm-hub dsh` | partly: no `--model` flag, the model comes from the dsh profile | `~/.dsh/.env` (`$DSH_HOME`), `DEEPSEEK_BASE_URL` and `DEEPSEEK_API_KEY` | github.com/deepseek-ai/deepseek-harness, docs/user/guide/providers.md |
| Amp | no | no | not supportable via llm-hub | Amp talks only to the Amp server (`AMP_API_KEY`, `amp login`). No custom model endpoint. | ampcode.com/docs/cli |
| Cursor | no | no | not supportable via llm-hub | Custom API keys cover named vendors in the IDE, with no base URL. `cursor-agent` has no endpoint setting. | cursor.com/docs/settings/api-keys |
| Gemini CLI | no | no | not supportable via llm-hub for now | Only `GOOGLE_GEMINI_BASE_URL`, which speaks the Gemini API (`/v1beta`). The hub has no such route. | google-gemini/gemini-cli docs |
| Antigravity | no | no | not supportable via llm-hub | No custom endpoint is documented. | antigravity docs (none found) |

The existing `aider`, `claude`, `cline`, `codex`, `goose`, `kilo`, `freehand`, `opencode`, `copilot-cli` and `pi` entries are in `docs/coding-agents.md`.

## Batch 2 (not added here)

These harnesses accept a custom OpenAI-compatible endpoint according to their docs, but this change does not add a `setup` or a launcher for them: Droid (`~/.factory/settings.json` `customModels`), Qwen Code (`OPENAI_*` env or `~/.qwen/settings.json`), Kimi Code (`KIMI_MODEL_*` env), Crush (`providers` in `crush.json`), Hermes (`~/.hermes/config.yaml`), Junie (`~/.junie/models/*.json`), mini-swe-agent (litellm env), OpenHands (`LLM_*` with `--override-with-envs`). Roo Code CLI, Auggie, Warp and Muse Code showed no custom endpoint. orch runs them with the hub by env where the CLI reads env (see orch-skill `docs/harness-support.md`).
