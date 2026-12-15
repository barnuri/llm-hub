use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::config_paths::ConfigPaths;
use super::json_config::JsonConfig;
use super::setup_plan::{SetupOutcome, SetupPlan};
use crate::services::launch::hub_endpoint::HubEndpoint;

/// `llm-hub setup freehand`: the hub as Freehand's `openai-chat` provider in
/// `$FREEHAND_HOME/config.json`, else `~/.freehand/config.json`.
///
/// Fields and file location: <https://github.com/microsoft/FreeHand/blob/main/docs/config.md>
/// (read 2026-12-15). The file holds the name of the key variable, never the key.
#[derive(Debug)]
pub struct FreehandSetup;

impl FreehandSetup {
    const FILE: &str = "config.json";
    const BACKUP: &str = "config.json.llm-hub.bak";
    const MODEL: &str = "hub/smart-auto-balance";

    /// What to tell the user after a run: the key variable to export, and the model warning.
    #[must_use]
    pub fn notes() -> String {
        format!(
            "Freehand reads the hub key from ${}: export it in your shell profile.\nFreehand pays off with frontier models only and has no sandbox: pick a strong model with `/model` and run it inside a container.",
            HubEndpoint::api_key_var()
        )
    }

    /// # Errors
    /// Returns a message when no config dir is known, or the existing file cannot be read or is
    /// not a JSON object (it stays untouched).
    pub fn plan(
        lookup: impl Fn(&str) -> Option<String>,
        endpoint: &HubEndpoint,
    ) -> Result<SetupOutcome, String> {
        let dir = ConfigPaths::dir(lookup, "FREEHAND_HOME", ".freehand")?;
        let path = dir.join(Self::FILE);
        let existing = SetupPlan::read_existing(&path)?;
        let content = Self::render(existing.as_deref(), endpoint)?;
        let mut plans = Vec::new();
        if let Some(backup) = Self::backup(&dir, existing.as_deref(), &content)? {
            plans.push(backup);
        }
        plans.push(SetupPlan { path, content });
        Ok(SetupOutcome::WriteMany(plans))
    }

    /// A copy of the old file, only when the run changes it and no backup exists yet.
    fn backup(
        dir: &Path,
        existing: Option<&str>,
        content: &str,
    ) -> Result<Option<SetupPlan>, String> {
        let Some(old) = existing.filter(|old| *old != content) else {
            return Ok(None);
        };
        let path: PathBuf = dir.join(Self::BACKUP);
        if SetupPlan::read_existing(&path)?.is_some() {
            return Ok(None);
        }
        Ok(Some(SetupPlan {
            path,
            content: old.to_string(),
        }))
    }

    fn render(existing: Option<&str>, endpoint: &HubEndpoint) -> Result<String, String> {
        let mut root = JsonConfig::parse_object(existing, Self::FILE)?;
        let hub = json!({
            "provider": "openai-chat",
            "api_base": endpoint.v1_url(),
            "api_key_env": HubEndpoint::api_key_var(),
            "model": Self::MODEL,
        });
        let hub: &Value = &hub;
        JsonConfig::merge(&mut root, hub.as_object().cloned().unwrap_or_default());
        JsonConfig::render(root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> HubEndpoint {
        HubEndpoint::from_lookup(|name| (name == "LLM_HUB_URL").then(|| "http://hub:8410".into()))
    }

    fn render(existing: Option<&str>) -> Value {
        serde_json::from_str(&FreehandSetup::render(existing, &endpoint()).unwrap()).unwrap()
    }

    #[test]
    fn writes_the_openai_chat_provider_without_the_key() {
        let config = render(None);

        assert_eq!(config["provider"], "openai-chat");
        assert_eq!(config["api_base"], "http://hub:8410/v1");
        assert_eq!(config["api_key_env"], "LLM_HUB_API_KEY");
        assert_eq!(config["model"], "hub/smart-auto-balance");
        assert!(!config.to_string().contains("secret"));
    }

    #[test]
    fn other_settings_stay() {
        let config = render(Some(
            r#"{"projects": {"/x": "trusted"}, "reasoning_effort": "low", "provider": "anthropic"}"#,
        ));

        assert_eq!(config["projects"]["/x"], "trusted");
        assert_eq!(config["reasoning_effort"], "low");
        assert_eq!(config["provider"], "openai-chat");
    }

    #[test]
    fn a_rerun_gives_the_same_file_and_no_backup() {
        let first = FreehandSetup::render(None, &endpoint()).unwrap();
        let second = FreehandSetup::render(Some(&first), &endpoint()).unwrap();

        assert_eq!(first, second);
        assert!(
            FreehandSetup::backup(Path::new("/nonexistent-fh"), Some(&first), &second)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_file_that_is_not_json_is_an_error_and_stays() {
        assert!(
            FreehandSetup::render(Some("{"), &endpoint())
                .unwrap_err()
                .contains("not valid JSON")
        );
    }

    #[test]
    fn a_changed_file_is_backed_up_once() {
        let dir = tempfile::tempdir().unwrap();
        let old = r#"{"provider": "anthropic"}"#;
        let lookup = |name: &str| {
            (name == "FREEHAND_HOME").then(|| dir.path().to_string_lossy().into_owned())
        };
        std::fs::write(dir.path().join("config.json"), old).unwrap();

        let outcome = FreehandSetup::plan(lookup, &endpoint()).unwrap();
        outcome.apply(false).unwrap();
        let backup = dir.path().join(FreehandSetup::BACKUP);
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), old);

        FreehandSetup::plan(lookup, &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), old);
        let message = FreehandSetup::plan(lookup, &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();
        assert!(message.contains("already up to date"));
    }

    #[test]
    fn a_new_home_gets_no_backup() {
        let dir = tempfile::tempdir().unwrap();
        let lookup = |name: &str| {
            (name == "FREEHAND_HOME").then(|| dir.path().to_string_lossy().into_owned())
        };

        FreehandSetup::plan(lookup, &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();

        assert!(!dir.path().join(FreehandSetup::BACKUP).exists());
        assert!(dir.path().join("config.json").is_file());
    }

    #[test]
    fn notes_name_the_key_variable_and_the_frontier_warning() {
        let notes = FreehandSetup::notes();

        assert!(notes.contains("$LLM_HUB_API_KEY"));
        assert!(notes.contains("frontier"));
    }
}
