# Cursor

Cursor's official model settings let you add provider keys. They do not document a custom base URL
for Cursor chat. A GitHub Copilot subscription does not configure Cursor's model settings.

Use llm-hub from the integrated terminal, or use the Claude Code and Codex extensions that Cursor
supports.

## Use Claude Code in the terminal

1. Install Claude Code in the environment where Cursor can find it.
2. Install and start llm-hub as described in the [IDE index](README.md#set-up-the-hub-first).
3. Open Cursor's integrated terminal in your project.
4. Run:

   ```sh
   llm-hub claude copilot/auto
   ```

## Use the Claude Code extension

1. Run `llm-hub setup claude` from a terminal.
2. Install the Claude Code extension in Cursor.
3. Reload Cursor.
4. Open the Claude Code panel and start a session.

Claude's official documentation lists Cursor as a supported installation target. The extension
reads Claude Code's user settings. The setup command writes the hub URL and key to
`$CLAUDE_CONFIG_DIR/settings.json`, or `~/.claude/settings.json` when `CLAUDE_CONFIG_DIR` is unset.

## Use the Codex extension

1. Run `llm-hub setup codex` from a terminal.
2. Install the Codex extension in Cursor.
3. Reload Cursor.
4. Open the Codex sidebar and start a chat.

The setup command writes the hub provider to `$CODEX_HOME/config.toml`, or `~/.codex/config.toml`
when `CODEX_HOME` is unset. The file holds the hub key in plain text.

For a non-persistent Codex session, use Cursor's integrated terminal and run:

```sh
llm-hub codex copilot/auto
```

## Why not use Cursor's API key fields

Cursor's API key fields pass keys to the named upstream provider. They do not expose a documented
custom base URL or provider setting for llm-hub. Do not place the hub endpoint in an OpenAI or
Anthropic key field.

## Sources

- [Cursor API keys](https://cursor.com/docs/settings/api-keys)
- [Cursor models](https://cursor.com/docs/models-and-pricing)
- [Claude Code IDE integrations](https://code.claude.com/docs/en/ide-integrations)
- [Codex IDE extension](https://developers.openai.com/codex/ide/)
