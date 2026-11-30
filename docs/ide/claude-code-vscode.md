# Use the Claude Code extension in VS Code with llm-hub

The official Anthropic extension runs Claude Code as a native VS Code interface. Configure Claude Code's user settings for llm-hub before you start the extension's first session.

## Prerequisite

Install VS Code 1.94 or later. Install llm-hub and start its background service as described in the [IDE setup](README.md#set-up-the-hub-first).

## Configure Claude Code

1. In a terminal, run the setup command:

   ```sh
   llm-hub setup claude
   ```

2. Install the official **Claude Code** extension by Anthropic from the Extensions view. On macOS, press `Cmd+Shift+X`; on Windows or Linux, press `Ctrl+Shift+X`.
3. Reload VS Code after the setup command and extension installation. Run **Developer: Reload Window** from the Command Palette if VS Code was already open.
4. Open the Claude Code panel from the Activity Bar, the editor toolbar, or the status bar.
5. Start a new session. If VS Code shows an Anthropic sign-in screen, reload the window and confirm that `settings.json` contains the llm-hub connection variables. The extension can use third-party providers without an Anthropic sign-in.
6. Open the model picker and select a model supplied by the hub, for example `copilot/auto` when your Copilot profile exposes it.

`llm-hub setup claude` writes Claude Code configuration to `$CLAUDE_CONFIG_DIR/settings.json`, or to `~/.claude/settings.json` when `CLAUDE_CONFIG_DIR` is unset. It sets `ANTHROPIC_BASE_URL` to the hub URL and `ANTHROPIC_AUTH_TOKEN` to the hub key, enables gateway model discovery, and merges the model picker list returned by the hub. Claude Code reads settings-file environment variables whenever it starts, regardless of how the process was launched, and the extension bundles its own Claude Code process.

The setup file contains the hub key in plain text. If you do not want to persist it, install the standalone `claude` CLI and run this in VS Code's integrated terminal instead:

```sh
llm-hub claude copilot/auto
```

That launcher sets the same connection variables for that process only. It also fetches the hub's Claude Code model settings when available.

## Check the connection

In the Claude Code panel, run `/status` or inspect the model picker. Hub model ids use `<profile>/<model>`. If no hub model appears, confirm that the background service responds at `http://127.0.0.1:8888` and run `llm-hub setup claude` again. If you enabled hub authentication, make sure the command can read the intended `LLM_HUB_API_KEY`.

## Sources

- [Use Claude Code in VS Code](https://code.claude.com/docs/en/vs-code)
- [Claude Code environment variables](https://code.claude.com/docs/en/env-vars)
- [VS Code agent harnesses](https://code.visualstudio.com/docs/agents/run/agent-harnesses)
- [llm-hub coding agents](../coding-agents.md)
