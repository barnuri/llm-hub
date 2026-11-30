# Use llm-hub from an IDE

llm-hub gives IDEs one local endpoint for the models on your GitHub Copilot subscription and any
other profiles you configure.

## Set up the hub first

1. Follow the [Copilot install guide](../copilot/README.md#install-in-one-command).
2. Run `llm-hub service install` once to keep the hub running.
3. Open <http://127.0.0.1:8888/models?profile=copilot>.
4. Copy a model id from the list. Hub model ids use `<profile>/<model>`, for example
   `copilot/auto`.

A foreground run uses `http://127.0.0.1:8410` by default. The background service uses
`http://127.0.0.1:8888`. These guides use the service address.

If you enabled hub authentication, create a hub key in the **API keys** tab. Send it as the client
API key. When hub authentication is off, the example value `unused` is sufficient.

| IDE or app | How it connects | Guide |
|---|---|---|
| VS Code | Custom Endpoint, or the Claude Code/Codex extension with launcher config | [VS Code](vscode.md) |
| Claude Code extension in VS Code | Claude Code user settings point the extension at the hub's Anthropic endpoint | [Claude Code for VS Code](claude-code-vscode.md) |
| Claude Desktop | No per-user custom base URL; use Claude Code, or an admin-managed Desktop-on-3P gateway deployment | [Claude Desktop](claude-desktop.md) |
| JetBrains IDEs | Integrated terminal; supported extensions use their own provider auth | [JetBrains IDEs](jetbrains.md) |
| Zed | OpenAI-compatible or Anthropic-compatible provider; external agents keep their own config | [Zed](zed.md) |
| Cursor | Integrated terminal or the Claude Code/Codex extension | [Cursor](cursor.md) |
| Continue, Cline and Roo Code | OpenAI-compatible custom base URL | [Third-party extensions](extensions.md) |

The hub exposes OpenAI Chat Completions at
`http://127.0.0.1:8888/v1/chat/completions`, OpenAI Responses at
`http://127.0.0.1:8888/v1/responses`, and Anthropic Messages at
`http://127.0.0.1:8888/v1/messages`.

## Sources

- [HTTP API](../http-api.md)
- [Configuration](../configuration.md)
- [Commands](../commands.md)
- [Coding agents](../coding-agents.md)
