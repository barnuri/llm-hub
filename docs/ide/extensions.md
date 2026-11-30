# Continue, Cline and Roo Code

These extensions accept an OpenAI-compatible base URL. Keep llm-hub running on
`http://127.0.0.1:8888` and use a model id from its Models page.

When hub authentication is off, the extensions still ask for an API key. Use `unused` as a local
placeholder. When hub authentication is on, enter a hub API key. Never enter the GitHub token.

## Continue

1. Install Continue for your IDE.
2. Open Continue's `config.yaml` configuration file.
3. Add an OpenAI-compatible model:

   ```yaml
   name: llm-hub
   version: 0.0.1
   schema: v1
   models:
     - name: Copilot Auto
       provider: openai
       apiBase: http://127.0.0.1:8888/v1
       apiKey: unused
       model: copilot/auto
       roles:
         - chat
       capabilities:
         - tool_use
   ```

4. Replace `apiKey` with your hub key when hub authentication is on.
5. Save the file.
6. Select **Copilot Auto** in Continue.

The capability list must match the selected model. Remove `tool_use` for a model that does not
support tool calls. Do not enable image input unless the hub model supports images.

## Cline

1. Install Cline for your IDE.
2. Open Cline settings.
3. Set **API Provider** to **OpenAI Compatible**.
4. Set **Base URL** to `http://127.0.0.1:8888/v1`.
5. Enter the hub API key. Use `unused` only when hub authentication is off.
6. Set **Model ID** to `copilot/auto`, or another model id from the hub Models page.
7. Set the model's context and capability values to the values shown for that model by the hub.
8. Select **Verify** if Cline offers it for the configuration.

## Roo Code

1. Install Roo Code for your IDE.
2. Open Roo Code settings.
3. Set **API Provider** to **OpenAI Compatible**.
4. Set **Base URL** to `http://127.0.0.1:8888/v1`.
5. Enter the hub API key. Use `unused` only when hub authentication is off.
6. Set **Model** to `copilot/auto`, or another model id from the hub Models page.
7. Set the model configuration to the values shown by the hub.

Roo Code requires native OpenAI-compatible tool calling. Choose a hub model that supports tool
calls.

## Check the connection

1. Open `http://127.0.0.1:8888/healthz` in a browser. It returns `ok`.
2. Open the extension.
3. Ask it to explain one small file without changing it.
4. Open the hub **Stats** page and confirm the request used the expected profile and model.

## Sources

- [Continue config reference](https://docs.continue.dev/reference)
- [Continue OpenAI provider](https://docs.continue.dev/customize/model-providers/top-level/openai)
- [Cline OpenAI Compatible](https://docs.cline.bot/provider-config/openai-compatible)
- [Roo Code OpenAI Compatible](https://docs.roocode.com/providers/openai-compatible)
