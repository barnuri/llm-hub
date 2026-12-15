use std::path::PathBuf;

use serde_json::{Map, Value, json};

use super::config_paths::ConfigPaths;
use super::json_config::JsonConfig;
use super::json_harness::JsonHarness;
use super::setup_plan::SetupOutcome;
use crate::services::launch::hub_endpoint::HubEndpoint;

/// `llm-hub setup qwen`: an `openai` entry in `modelProviders` of `~/.qwen/settings.json`
/// (`$QWEN_HOME`). The entry names `envKey: LLM_HUB_API_KEY`, and the docs say credentials are
/// never stored in settings (QwenLM/qwen-code, docs/users/configuration/model-providers.md and
/// settings.md, read 2026-12-15). `security.auth.selectedType` and `model.name` are set only when
/// the user has not set them.
#[derive(Debug)]
pub struct QwenSetup;

impl QwenSetup {
    const NAME: &str = "llm-hub";
    const MODEL: &str = "hub/smart-auto-balance";

    fn path(lookup: impl Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
        Ok(ConfigPaths::dir(lookup, "QWEN_HOME", ".qwen")?.join("settings.json"))
    }

    fn is_ours(entry: &Value) -> bool {
        entry.get("name").and_then(Value::as_str) == Some(Self::NAME)
    }

    fn providers(map: &mut Map<String, Value>) -> Result<&mut Vec<Value>, String> {
        let table = JsonConfig::object_entry(map, "modelProviders")?;
        if !matches!(table.get("openai"), Some(Value::Array(_))) {
            table.insert("openai".into(), Value::Array(Vec::new()));
        }
        match table.get_mut("openai") {
            Some(Value::Array(list)) => Ok(list),
            _ => Err("cannot edit modelProviders.openai as a list".into()),
        }
    }

    /// # Errors
    /// Returns a message when no config dir is known or the file is not valid JSON.
    pub fn plan(
        lookup: impl Fn(&str) -> Option<String>,
        endpoint: &HubEndpoint,
    ) -> Result<SetupOutcome, String> {
        let path = Self::path(lookup)?;
        let (existing, mut map) = JsonHarness::load(&path)?;
        let list = Self::providers(&mut map)?;
        list.retain(|entry| !Self::is_ours(entry));
        list.push(json!({
            "id": Self::MODEL,
            "name": Self::NAME,
            "envKey": HubEndpoint::api_key_var(),
            "baseUrl": endpoint.v1_url(),
        }));
        let auth =
            JsonConfig::object_entry(JsonConfig::object_entry(&mut map, "security")?, "auth")?;
        auth.entry("selectedType")
            .or_insert_with(|| json!("openai"));
        let model = JsonConfig::object_entry(&mut map, "model")?;
        model.entry("name").or_insert_with(|| json!(Self::MODEL));
        JsonHarness::outcome(&path, existing, map)
    }

    /// # Errors
    /// Returns a message when no config dir is known or the file cannot be read.
    pub fn unplan(lookup: impl Fn(&str) -> Option<String>) -> Result<SetupOutcome, String> {
        JsonHarness::removal(&Self::path(lookup)?, |map| {
            let Ok(list) = Self::providers(map) else {
                return false;
            };
            let before = list.len();
            list.retain(|entry| !Self::is_ours(entry));
            let removed = list.len() != before;
            if removed
                && let Ok(model) = JsonConfig::object_entry(map, "model")
                && model.get("name").and_then(Value::as_str) == Some(Self::MODEL)
            {
                model.remove("name");
            }
            removed
        })
    }

    /// # Errors
    /// Returns a message when no config dir is known or the file cannot be read.
    pub fn status(lookup: impl Fn(&str) -> Option<String>) -> Result<String, String> {
        let path = Self::path(lookup)?;
        let (_, mut map) = JsonHarness::load(&path)?;
        let configured = Self::providers(&mut map)?.iter().any(Self::is_ours);
        Ok(JsonHarness::status_line(&path, configured))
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
        move |name| (name == "QWEN_HOME").then(|| value.clone())
    }

    #[test]
    fn the_entry_holds_no_key_and_the_user_choice_of_model_stays() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        std::fs::write(&file, r#"{"model":{"name":"mine"},"ui":{"theme":"x"}}"#).unwrap();

        QwenSetup::plan(home(&dir), &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();

        let text = std::fs::read_to_string(&file).unwrap();
        let json: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json["model"]["name"], "mine");
        assert_eq!(json["ui"]["theme"], "x");
        assert_eq!(json["security"]["auth"]["selectedType"], "openai");
        assert_eq!(
            json["modelProviders"]["openai"][0]["envKey"],
            "LLM_HUB_API_KEY"
        );
        assert_eq!(
            json["modelProviders"]["openai"][0]["baseUrl"],
            "http://hub:8410/v1"
        );
        assert!(!text.contains("sk-"));
        assert!(dir.path().join("settings.json.llm-hub.bak").exists());
    }

    #[test]
    fn setup_twice_is_a_no_op_and_unsetup_removes_only_the_entry() {
        let dir = tempfile::tempdir().unwrap();

        QwenSetup::plan(home(&dir), &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();
        let again = QwenSetup::plan(home(&dir), &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();
        assert!(again.contains("already up to date"));
        assert!(
            QwenSetup::status(home(&dir))
                .unwrap()
                .starts_with("configured")
        );

        QwenSetup::unplan(home(&dir)).unwrap().apply(false).unwrap();
        assert!(
            QwenSetup::status(home(&dir))
                .unwrap()
                .starts_with("not configured")
        );
        let json: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("settings.json")).unwrap(),
        )
        .unwrap();
        assert!(json["model"].get("name").is_none());
    }
}
