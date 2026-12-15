use super::hub_endpoint::HubEndpoint;
use crate::schemas::launch::launch_args::LaunchArgs;
use crate::schemas::launch::launch_spec::LaunchSpec;

/// Launches Grok Build against the hub. The hub is defined as the `llm-hub` model through the
/// inline `GROK_CONFIG` overlay (github.com/xai-org/grok-build, docs 11-custom-models.md, read
/// 2026-12-15), so no file changes. The key stays in `LLM_HUB_API_KEY`.
#[derive(Debug)]
pub struct GrokLauncher;

impl GrokLauncher {
    #[must_use]
    pub fn spec(endpoint: &HubEndpoint, args: LaunchArgs) -> LaunchSpec {
        let model = args
            .model()
            .map_or_else(|| "hub/smart-auto-balance".to_string(), str::to_string);
        let overlay = serde_json::json!({
            "model": {"llm-hub": {
                "name": "llm-hub",
                "model": model,
                "base_url": endpoint.v1_url(),
                "env_key": HubEndpoint::api_key_var(),
                "api_backend": "chat_completions",
            }}
        });
        LaunchSpec::new("grok")
            .env(HubEndpoint::api_key_var(), endpoint.api_key())
            .env("GROK_CONFIG", overlay.to_string())
            .arg("--model")
            .arg("llm-hub")
            .args(args.into_passthrough())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> HubEndpoint {
        HubEndpoint::from_lookup(|name| match name {
            "LLM_HUB_URL" => Some("http://hub:8410/".into()),
            "LLM_HUB_API_KEY" => Some("secret".into()),
            _ => None,
        })
    }

    #[test]
    fn defines_the_hub_model_in_the_overlay_and_selects_it() {
        let spec = GrokLauncher::spec(
            &endpoint(),
            LaunchArgs::from_strs(&["copilot/m", "-p", "hi"]),
        );

        assert_eq!(spec.program(), "grok");
        assert_eq!(spec.argv(), ["--model", "llm-hub", "-p", "hi"]);
        let overlay = spec.env_value("GROK_CONFIG").unwrap();
        assert!(overlay.contains("\"base_url\":\"http://hub:8410/v1\""));
        assert!(overlay.contains("\"model\":\"copilot/m\""));
        assert!(!overlay.contains("secret"));
        assert_eq!(spec.env_value("LLM_HUB_API_KEY"), Some("secret"));
    }
}
