use std::path::PathBuf;

use serde_json::json;

use super::config_paths::ConfigPaths;
use super::json_config::JsonConfig;
use super::setup_plan::{SetupOutcome, SetupPlan};
use crate::services::launch::hub_endpoint::HubEndpoint;

/// Persistent setup for endpoint-capable coding agents.
#[derive(Debug)]
pub struct AgentSetup;

impl AgentSetup {
    #[must_use]
    pub fn aider(endpoint: &HubEndpoint) -> SetupOutcome {
        SetupOutcome::Manual(format!(
            "Aider reads its provider from the environment. Add these lines to your shell profile:\nexport OPENAI_BASE_URL={}\nexport OPENAI_API_KEY={}",
            endpoint.v1_url(),
            endpoint.api_key(),
        ))
    }

    #[must_use]
    pub fn goose(endpoint: &HubEndpoint) -> SetupOutcome {
        SetupOutcome::Manual(format!(
            "Goose reads its provider from the environment. Add these lines to your shell profile:\nexport GOOSE_PROVIDER__TYPE=openai\nexport GOOSE_PROVIDER__HOST={}\nexport GOOSE_PROVIDER__API_KEY={}\nexport GOOSE_MODEL=hub/smart-auto-balance",
            endpoint.v1_url(),
            endpoint.api_key(),
        ))
    }

    /// # Errors
    /// Returns a message when the Cline config path or JSON cannot be resolved.
    pub fn cline(
        lookup: impl Fn(&str) -> Option<String>,
        endpoint: &HubEndpoint,
    ) -> Result<SetupOutcome, String> {
        let directory = ConfigPaths::dir(&lookup, "CLINE_CONFIG_DIR", ".config/cline")?;
        Self::json_plan(
            directory.join("settings.json"),
            "cline settings",
            &json!({
                "apiProvider": "openai",
                "openAiBaseUrl": endpoint.v1_url(),
                "openAiApiKey": endpoint.api_key(),
                "openAiModelId": "hub/smart-auto-balance",
            }),
        )
    }

    /// # Errors
    /// Returns a message when the Kilo config path or JSON cannot be resolved.
    pub fn kilo(
        lookup: impl Fn(&str) -> Option<String>,
        endpoint: &HubEndpoint,
    ) -> Result<SetupOutcome, String> {
        let directory = ConfigPaths::dir(&lookup, "XDG_CONFIG_HOME", ".config")?;
        let path = directory.join("kilo/kilo.jsonc");
        let provider = json!({
            "provider": {
                "llm-hub": {
                    "npm": "@ai-sdk/openai-compatible",
                    "name": "llm-hub",
                    "options": {
                        "baseURL": endpoint.v1_url(),
                        "apiKey": endpoint.api_key(),
                    }
                }
            }
        });
        Self::json_plan(path, "Kilo config", &provider)
    }

    fn json_plan(
        path: PathBuf,
        label: &str,
        replacement: &serde_json::Value,
    ) -> Result<SetupOutcome, String> {
        let existing = SetupPlan::read_existing(&path)?;
        let mut config = JsonConfig::parse_object(existing.as_deref(), label)?;
        let replacement = replacement.as_object().cloned().unwrap_or_default();
        JsonConfig::merge(&mut config, replacement);
        Ok(SetupOutcome::Write(SetupPlan {
            path,
            content: JsonConfig::render(config)?,
        }))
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
    fn aider_and_goose_print_environment_setup() {
        let aider = AgentSetup::aider(&endpoint()).apply(true).unwrap();
        let goose = AgentSetup::goose(&endpoint()).apply(true).unwrap();

        assert!(aider.contains("OPENAI_BASE_URL=http://hub:8410/v1"));
        assert!(goose.contains("GOOSE_PROVIDER__HOST=http://hub:8410/v1"));
    }

    #[test]
    fn cline_merges_provider_settings_into_existing_config() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".config/cline/settings.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"keep":true}"#).unwrap();

        AgentSetup::cline(
            |name| (name == "HOME").then(|| home.path().to_string_lossy().into_owned()),
            &endpoint(),
        )
        .unwrap()
        .apply(false)
        .unwrap();
        let config: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();

        assert_eq!(config["keep"], true);
        assert_eq!(config["apiProvider"], "openai");
        assert_eq!(config["openAiApiKey"], "secret");
    }

    #[test]
    fn kilo_uses_xdg_config_and_preserves_existing_settings() {
        let xdg = tempfile::tempdir().unwrap();
        let path = xdg.path().join("kilo/kilo.jsonc");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"keep":true}"#).unwrap();

        AgentSetup::kilo(
            |name| (name == "XDG_CONFIG_HOME").then(|| xdg.path().to_string_lossy().into_owned()),
            &endpoint(),
        )
        .unwrap()
        .apply(false)
        .unwrap();
        let config: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();

        assert_eq!(config["keep"], true);
        assert_eq!(config["provider"]["llm-hub"]["options"]["apiKey"], "secret");
    }
}
