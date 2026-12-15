use std::path::PathBuf;

use serde_json::{Map, Value, json};

use super::json_harness::JsonHarness;
use super::setup_plan::SetupOutcome;
use crate::services::launch::hub_endpoint::HubEndpoint;

/// `llm-hub setup droid`: one entry in `customModels` of `~/.factory/settings.json`. The entry has
/// `provider: generic-chat-completion-api` (the `OpenAI` Chat Completions route) and
/// `apiKey: ${LLM_HUB_API_KEY}`, so the key stays in the environment
/// (docs.factory.ai/cli/configuration/byok and /settings, read 2026-12-15). The docs name no
/// variable that moves the file, so only `HOME` is used.
#[derive(Debug)]
pub struct FactorySetup;

impl FactorySetup {
    const ID: &str = "custom:llm-hub";
    const MODELS: &str = "customModels";

    fn path(lookup: impl Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
        let home = lookup("HOME")
            .filter(|home| !home.is_empty())
            .ok_or("cannot find the config dir: set HOME")?;
        Ok(PathBuf::from(home).join(".factory").join("settings.json"))
    }

    fn is_ours(entry: &Value) -> bool {
        entry.get("id").and_then(Value::as_str) == Some(Self::ID)
    }

    fn entry(endpoint: &HubEndpoint) -> Value {
        json!({
            "model": "hub/smart-auto-balance",
            "displayName": "llm-hub",
            "id": Self::ID,
            "baseUrl": endpoint.v1_url(),
            "apiKey": format!("${{{}}}", HubEndpoint::api_key_var()),
            "provider": "generic-chat-completion-api",
            "maxOutputTokens": 16384,
        })
    }

    fn models(map: &mut Map<String, Value>) -> &mut Vec<Value> {
        if !matches!(map.get(Self::MODELS), Some(Value::Array(_))) {
            map.insert(Self::MODELS.into(), Value::Array(Vec::new()));
        }
        match map.get_mut(Self::MODELS) {
            Some(Value::Array(models)) => models,
            _ => unreachable!("customModels was just made an array"),
        }
    }

    /// # Errors
    /// Returns a message when `HOME` is unknown or the file is not valid JSON.
    pub fn plan(
        lookup: impl Fn(&str) -> Option<String>,
        endpoint: &HubEndpoint,
    ) -> Result<SetupOutcome, String> {
        let path = Self::path(lookup)?;
        let (existing, mut map) = JsonHarness::load(&path)?;
        let models = Self::models(&mut map);
        models.retain(|entry| !Self::is_ours(entry));
        models.push(Self::entry(endpoint));
        JsonHarness::outcome(&path, existing, map)
    }

    /// # Errors
    /// Returns a message when `HOME` is unknown or the file cannot be read.
    pub fn unplan(lookup: impl Fn(&str) -> Option<String>) -> Result<SetupOutcome, String> {
        JsonHarness::removal(&Self::path(lookup)?, |map| {
            let models = Self::models(map);
            let before = models.len();
            models.retain(|entry| !Self::is_ours(entry));
            models.len() != before
        })
    }

    /// # Errors
    /// Returns a message when `HOME` is unknown or the file cannot be read.
    pub fn status(lookup: impl Fn(&str) -> Option<String>) -> Result<String, String> {
        let path = Self::path(lookup)?;
        let (_, mut map) = JsonHarness::load(&path)?;
        let configured = Self::models(&mut map).iter().any(Self::is_ours);
        Ok(JsonHarness::status_line(&path, configured))
    }

    /// Printed after the write.
    #[must_use]
    pub fn notes() -> &'static str {
        "Select the model in droid with /model (custom:llm-hub). Export LLM_HUB_API_KEY before you start droid."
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

    fn home(dir: &tempfile::TempDir) -> impl Fn(&str) -> Option<String> + use<> {
        let value = dir.path().to_string_lossy().to_string();
        move |name| (name == "HOME").then(|| value.clone())
    }

    #[test]
    fn the_user_models_and_keys_survive_and_the_key_stays_in_the_env() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".factory/settings.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            r#"{"theme":"dark","customModels":[{"id":"custom:mine","model":"x"}]}"#,
        )
        .unwrap();

        FactorySetup::plan(home(&dir), &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();

        let text = std::fs::read_to_string(&file).unwrap();
        let json: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json["theme"], "dark");
        assert_eq!(json["customModels"].as_array().unwrap().len(), 2);
        assert!(text.contains("\"baseUrl\": \"http://hub:8410/v1\""));
        assert!(text.contains("${LLM_HUB_API_KEY}"));
        assert!(
            dir.path()
                .join(".factory/settings.json.llm-hub.bak")
                .exists()
        );
    }

    #[test]
    fn setup_twice_is_a_no_op_and_unsetup_leaves_the_user_model() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".factory/settings.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, r#"{"customModels":[{"id":"custom:mine"}]}"#).unwrap();

        FactorySetup::plan(home(&dir), &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();
        let first = std::fs::read_to_string(&file).unwrap();
        let again = FactorySetup::plan(home(&dir), &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();
        assert!(again.contains("already up to date"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), first);
        assert!(
            FactorySetup::status(home(&dir))
                .unwrap()
                .starts_with("configured")
        );

        FactorySetup::unplan(home(&dir))
            .unwrap()
            .apply(false)
            .unwrap();
        let json: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(json["customModels"][0]["id"], "custom:mine");
        assert_eq!(json["customModels"].as_array().unwrap().len(), 1);
        assert!(
            FactorySetup::status(home(&dir))
                .unwrap()
                .starts_with("not configured")
        );
    }
}
