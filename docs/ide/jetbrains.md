# JetBrains IDEs

JetBrains AI Assistant's integrated Claude Agent and Codex require keys issued by Anthropic or
OpenAI. Its Codex integration explicitly rejects third-party keys. Its official agent docs do not
show a custom base URL setting for these agents.

Use llm-hub through the IDE's integrated terminal instead.

## Use Claude Code

1. Install Claude Code.
2. Install and start llm-hub as described in the [IDE index](README.md#set-up-the-hub-first).
3. Open the JetBrains integrated terminal in your project.
4. Run:

   ```sh
   llm-hub claude copilot/auto
   ```

5. Select another model with `/model` when needed.

## Use Codex

1. Install Codex CLI.
2. Install and start llm-hub as described in the [IDE index](README.md#set-up-the-hub-first).
3. Open the JetBrains integrated terminal in your project.
4. Run:

   ```sh
   llm-hub codex copilot/auto
   ```

The command sets a temporary OpenAI Responses provider at the hub's `/v1` base URL. It does not
change `~/.codex/config.toml`.

## Use persistent launcher settings

To make the plain `claude` or `codex` command use the hub in the terminal, run one of:

```sh
llm-hub setup claude
llm-hub setup codex
```

Review the files before running in shared or synchronized environments. Both files hold the hub
key in plain text. The Claude file is `$CLAUDE_CONFIG_DIR/settings.json` or
`~/.claude/settings.json`. The Codex file is `$CODEX_HOME/config.toml` or `~/.codex/config.toml`.

## Claude Agent and Codex agent panels

JetBrains documents Claude Agent and Codex as integrated agents with their own authentication
methods. Do not enter a hub key as an Anthropic or OpenAI key in those panels. The verified route to
llm-hub from a JetBrains IDE is the integrated terminal.

## Sources

- [JetBrains Claude Agent](https://www.jetbrains.com/help/ai-assistant/claude-agent.html)
- [JetBrains Codex](https://www.jetbrains.com/help/ai-assistant/codex-agent.html)
- [JetBrains agent activation](https://www.jetbrains.com/help/ai-assistant/activate-agents.html)
