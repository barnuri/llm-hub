# Zed

Zed can connect its own AI features to an OpenAI-compatible or Anthropic-compatible endpoint.
External Agents use their own configuration.

## Add an OpenAI-compatible provider

1. Install and start llm-hub as described in the [IDE index](README.md#set-up-the-hub-first).
2. Run `agent: open settings` in Zed.
3. Open **LLM Providers** and select **Add Provider**.
4. Select **OpenAI** for the protocol.
5. Name the provider `llm-hub`.
6. Set the API URL to `http://127.0.0.1:8888/v1`.
7. Enter your hub key. If hub authentication is off, enter `unused`.
8. Enter a model id from the hub's model list, for example `copilot/auto`.
9. Enter the model's context window from the hub Models page.

Zed supports the equivalent `settings.json` configuration. Use the provider UI to store the key in
the system keychain.

```json
{
  "language_models": {
    "openai_compatible": {
      "llm-hub": {
        "api_url": "http://127.0.0.1:8888/v1",
        "available_models": [
          {
            "name": "copilot/auto",
            "display_name": "Copilot Auto",
            "max_tokens": 200000
          }
        ]
      }
    }
  }
}
```

Replace `200000` with the context window of the selected model. Do not put the API key in
`settings.json`.

If the selected model requires OpenAI Responses instead of Chat Completions, set
`capabilities.chat_completions` to `false` in the model entry. Leave the API URL at `/v1`.

## Add an Anthropic-compatible provider

1. Run `agent: open settings`.
2. Open **LLM Providers**, select **Add Provider**, and choose **Anthropic**.
3. Set the API URL to `http://127.0.0.1:8888`.
4. Enter your hub key.
5. Enter a hub model id and its context window.

Zed adds `/v1/messages` for Anthropic-compatible providers.

## Use Claude Code or Codex as an external agent

Claude Agent and Codex run as External Agents. Zed does not automatically apply its LLM provider
keys to those processes.

1. Configure the agent once with `llm-hub setup claude` or `llm-hub setup codex`.
2. Install the matching External Agent from Zed's ACP Registry.
3. Start a thread for that agent.

These setup commands store the hub key in the agent's user configuration. If you do not want a
persisted key, run `llm-hub claude copilot/auto` or `llm-hub codex copilot/auto` in a Zed terminal
thread instead.

## Sources

- [Zed local models](https://zed.dev/docs/ai/use-a-local-model#openai-compatible)
- [Zed API access](https://zed.dev/docs/ai/use-api-access#openai-compatible)
- [Zed External Agents](https://zed.dev/docs/ai/external-agents)
