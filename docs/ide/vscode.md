# VS Code

## Use a custom endpoint in Copilot Chat

1. Install VS Code's GitHub Copilot extensions and sign in with your GitHub account.
2. Install and start llm-hub as described in the [IDE index](README.md#set-up-the-hub-first).
3. Open the model picker in Chat.
4. Select **Manage Language Models**.
5. Select **Add Models**, then **Custom Endpoint**.
6. Enter `llm-hub` as the group name.
7. Enter your hub key. If hub authentication is off, enter `unused`.
8. Select **Chat Completions**, **Responses**, or **Messages**.
9. Update the generated `chatLanguageModels.json` entry.

For Chat Completions, use this structure. Replace the model and token limits with values from the hub's model list and Models page. The selected model must support tool calling for use in agent chat.

```json
[
  {
    "name": "llm-hub",
    "vendor": "customendpoint",
    "apiKey": "${input:llmHubApiKey}",
    "apiType": "chat-completions",
    "models": [
      {
        "id": "copilot/auto",
        "name": "Copilot Auto",
        "url": "http://127.0.0.1:8888/v1/chat/completions",
        "toolCalling": true,
        "vision": false,
        "maxInputTokens": 200000,
        "maxOutputTokens": 16000
      }
    ]
  }
]
```

For Responses, set `apiType` to `responses`, use
`http://127.0.0.1:8888/v1/responses`, and set `statefulResponses` to `false`. The hub serves a
stateless Responses endpoint.

For Anthropic Messages, set `apiType` to `messages`, use
`http://127.0.0.1:8888/v1/messages`, and use a model from the Copilot profile.

Do not put a real key in `chatLanguageModels.json`. Use an input variable so VS Code stores the key
in secret storage.

The token limits above are examples, not values discovered from the hub. Read the selected model's
limits on the hub Models page before setting `maxInputTokens` and `maxOutputTokens`.

## Use the Claude Code extension

The Claude Code extension accepts a third-party endpoint through Claude Code settings.

1. Run `llm-hub setup claude`.
2. Install the Claude Code extension.
3. Restart VS Code so the extension reads the updated user settings.
4. Open the Claude Code panel and start a session.

`llm-hub setup claude` writes the hub URL and key to
`$CLAUDE_CONFIG_DIR/settings.json`, or `~/.claude/settings.json` when `CLAUDE_CONFIG_DIR` is unset.
The file holds the hub key in plain text. If that is not acceptable, use the integrated terminal and
run `llm-hub claude copilot/auto` for each session instead.

## Use the Codex extension

The Codex IDE extension reads Codex CLI configuration.

1. Run `llm-hub setup codex`.
2. Install the Codex extension.
3. Restart VS Code.
4. Open the Codex sidebar and start a chat.

`llm-hub setup codex` writes the llm-hub provider to `$CODEX_HOME/config.toml`, or
`~/.codex/config.toml` when `CODEX_HOME` is unset. To avoid persistent configuration, open the
integrated terminal and run `llm-hub codex copilot/auto`.

## Sources

- [VS Code AI language models](https://code.visualstudio.com/docs/agent-customization/language-models)
- [Claude Code in VS Code](https://code.claude.com/docs/en/ide-integrations)
- [Codex IDE extension](https://developers.openai.com/codex/ide/)
