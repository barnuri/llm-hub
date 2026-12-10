use super::hub_endpoint::HubEndpoint;
use crate::schemas::launch::launch_args::LaunchArgs;
use crate::schemas::launch::launch_spec::LaunchSpec;

/// Launches Kilo through the same OpenAI-compatible provider contract as `OpenCode`.
#[derive(Debug)]
pub struct OpencodeHarnessLauncher;

impl OpencodeHarnessLauncher {
    const CONFIG_VAR: &str = "KILO_CONFIG_CONTENT";

    #[must_use]
    pub fn spec(endpoint: &HubEndpoint, args: LaunchArgs) -> LaunchSpec {
        let model = args.model().unwrap_or("hub/smart-auto-balance");
        let config = serde_json::json!({
            "enabled_providers": ["llm-hub"],
            "provider": {
                "llm-hub": {
                    "npm": "@ai-sdk/openai-compatible",
                    "name": "llm-hub",
                    "options": {
                        "baseURL": endpoint.v1_url(),
                        "apiKey": format!("{{env:{}}}", HubEndpoint::api_key_var()),
                    },
                    "models": { model: {} },
                }
            },
            "model": format!("llm-hub/{model}"),
        });
        LaunchSpec::new("kilo")
            .env(HubEndpoint::api_key_var(), endpoint.api_key())
            .env(Self::CONFIG_VAR, config.to_string())
            .args(args.into_passthrough())
    }

    #[must_use]
    pub fn cline(endpoint: &HubEndpoint, args: LaunchArgs) -> LaunchSpec {
        let model = args.model().unwrap_or("hub/smart-auto-balance");
        LaunchSpec::new("cline")
            .env("CLINE_API_PROVIDER", "openai")
            .env("CLINE_API_BASE_URL", endpoint.v1_url())
            .env("CLINE_API_KEY", endpoint.api_key())
            .env("CLINE_MODEL_ID", model)
            .args(args.into_passthrough())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    fn endpoint() -> HubEndpoint {
        HubEndpoint::from_lookup(|name| match name {
            "LLM_HUB_URL" => Some("http://hub:8410".into()),
            "LLM_HUB_API_KEY" => Some("secret".into()),
            _ => None,
        })
    }

    #[test]
    fn kilo_gets_an_ephemeral_provider_config() {
        let spec = OpencodeHarnessLauncher::spec(
            &endpoint(),
            LaunchArgs::from_strs(&["kilo/kilo-auto/free", "run", "--auto", "task"]),
        );
        let config: Value =
            serde_json::from_str(spec.env_value("KILO_CONFIG_CONTENT").unwrap()).unwrap();

        assert_eq!(spec.program(), "kilo");
        assert_eq!(spec.env_value("LLM_HUB_API_KEY"), Some("secret"));
        assert_eq!(
            config["provider"]["llm-hub"]["options"]["baseURL"],
            "http://hub:8410/v1"
        );
        assert_eq!(config["model"], "llm-hub/kilo/kilo-auto/free");
        assert_eq!(spec.argv(), ["run", "--auto", "task"]);
    }

    #[test]
    fn cline_gets_openai_compatible_environment() {
        let spec = OpencodeHarnessLauncher::cline(
            &endpoint(),
            LaunchArgs::from_strs(&["copilot-free/gpt-4.1", "--json", "task"]),
        );

        assert_eq!(spec.program(), "cline");
        assert_eq!(spec.env_value("CLINE_API_PROVIDER"), Some("openai"));
        assert_eq!(
            spec.env_value("CLINE_API_BASE_URL"),
            Some("http://hub:8410/v1")
        );
        assert_eq!(
            spec.env_value("CLINE_MODEL_ID"),
            Some("copilot-free/gpt-4.1")
        );
        assert_eq!(spec.argv(), ["--json", "task"]);
    }
}
