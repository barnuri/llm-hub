use super::config_paths::ConfigPaths;
use super::marked_block::MarkedBlock;
use super::setup_plan::SetupOutcome;
use crate::services::launch::hub_endpoint::HubEndpoint;

/// `llm-hub setup grok`: a `[model.llm-hub]` table in `~/.grok/config.toml` (or `$GROK_HOME`).
///
/// Format: `[model.<name>]` with `base_url`, `env_key` and `api_backend = "chat_completions"`
/// (github.com/xai-org/grok-build, docs/user-guide/11-custom-models.md, read 2026-12-15).
/// The key stays in the environment variable `env_key` names, never in the file.
#[derive(Debug)]
pub struct GrokSetup;

impl GrokSetup {
    const FILE: &str = "config.toml";

    /// # Errors
    /// Returns a message when no config dir is known or the existing file cannot be read.
    pub fn plan(
        lookup: impl Fn(&str) -> Option<String>,
        endpoint: &HubEndpoint,
    ) -> Result<SetupOutcome, String> {
        let path = ConfigPaths::dir(lookup, "GROK_HOME", ".grok")?.join(Self::FILE);
        MarkedBlock::outcome(&path, "grok", &Self::body(endpoint))
    }

    /// # Errors
    /// Returns a message when no config dir is known or the file cannot be read.
    pub fn unplan(lookup: impl Fn(&str) -> Option<String>) -> Result<SetupOutcome, String> {
        MarkedBlock::removal(&ConfigPaths::dir(lookup, "GROK_HOME", ".grok")?.join(Self::FILE))
    }

    /// # Errors
    /// Returns a message when no config dir is known or the file cannot be read.
    pub fn status(lookup: impl Fn(&str) -> Option<String>) -> Result<String, String> {
        MarkedBlock::status(&ConfigPaths::dir(lookup, "GROK_HOME", ".grok")?.join(Self::FILE))
    }

    fn body(endpoint: &HubEndpoint) -> String {
        format!(
            "[model.llm-hub]\nname = \"llm-hub\"\nmodel = \"hub/smart-auto-balance\"\nbase_url = {url}\nenv_key = {key}\napi_backend = \"chat_completions\"",
            url = serde_json::Value::from(endpoint.v1_url()),
            key = serde_json::Value::from(HubEndpoint::api_key_var()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> HubEndpoint {
        HubEndpoint::from_lookup(|name| {
            (name == "LLM_HUB_URL").then(|| "http://hub:8410".to_string())
        })
    }

    #[test]
    fn the_table_points_at_the_hub_and_holds_no_key() {
        let body = GrokSetup::body(&endpoint());

        assert!(body.contains("base_url = \"http://hub:8410/v1\""));
        assert!(body.contains("env_key = \"LLM_HUB_API_KEY\""));
        assert!(!body.contains("sk-"));
    }

    #[test]
    fn grok_home_picks_the_file_and_the_user_config_survives() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_string_lossy().to_string();
        std::fs::write(dir.path().join("config.toml"), "[ui]\ntheme = \"dark\"\n").unwrap();

        let outcome = GrokSetup::plan(
            |name| (name == "GROK_HOME").then(|| home.clone()),
            &endpoint(),
        )
        .unwrap();
        outcome.apply(false).unwrap();

        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(text.starts_with("[ui]\ntheme = \"dark\""));
        assert!(text.contains("[model.llm-hub]"));
        assert!(dir.path().join("config.toml.llm-hub.bak").exists());
    }
}
