# Use llm-hub with Claude Desktop

Claude Desktop does not provide a per-user setting for an arbitrary custom inference base URL in its normal Chat, Cowork, or Code tabs. Do not put the llm-hub URL in an MCP connector: connectors add tools and data sources, not an inference provider.

## Supported alternative: Claude Code

Use a Claude Code client that reads `ANTHROPIC_BASE_URL` and `ANTHROPIC_AUTH_TOKEN`:

- Run `llm-hub claude copilot/auto` in a terminal.
- Use the [Claude Code extension in VS Code](claude-code-vscode.md), including VS Code-compatible editors that support that extension.
- The ordinary Desktop app is not a substitute for one of those clients when you need Claude Code to read llm-hub's custom base URL.

For terminal and IDE use, `llm-hub setup claude` persists the hub connection in Claude Code's user settings. The command writes the hub key in plain text. Use `llm-hub claude <model>` for a process-local connection when you do not want that file.

## Enterprise alternative: Claude Desktop on 3P

Anthropic documents a separate, organization-managed deployment called Claude Desktop on 3P. That deployment can route inference to Amazon Bedrock, Google Cloud's Agent Platform, Microsoft Foundry, or an LLM gateway. It is configured by an administrator through the Enterprise Admin Console, an MDM profile, or a bootstrap server. It is not a general custom endpoint field in the consumer Desktop app.

The documented LLM gateway deployment is an Enterprise setup. Verify its gateway requirements before attempting to use llm-hub there; this guide does not provide an llm-hub-specific Desktop deployment procedure because Anthropic's Desktop-on-3P gateway requirements have not been verified against llm-hub.

## Sources

- [Get started with the Claude desktop app](https://code.claude.com/docs/en/desktop-quickstart)
- [Use Claude Code Desktop](https://code.claude.com/docs/en/desktop)
- [Use connectors to extend Claude's capabilities](https://support.claude.com/en/articles/11176164)
- [Compare cloud providers and Claude Desktop on 3P](https://support.claude.com/en/articles/18466110)
- [Move to Claude Desktop on 3P](https://support.claude.com/en/articles/18426225-move-from-claude-enterprise-to-claude-desktop-on-a-cloud-provider)
- [llm-hub coding agents](../coding-agents.md)
