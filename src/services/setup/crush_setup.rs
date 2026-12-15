use std::path::PathBuf;

use serde_json::{Value, json};

use super::config_paths::ConfigPaths;
use super::json_config::JsonConfig;
use super::json_harness::JsonHarness;
use super::setup_plan::SetupOutcome;
use crate::services::launch::hub_endpoint::HubEndpoint;

/// `llm-hub setup crush`: a `providers.llm-hub` entry of type `completions` in
/// `<config dir>/crush/crush.json` (`$XDG_CONFIG_HOME`, else `~/.config`). The key is
/// `$LLM_HUB_API_KEY`, which Crush resolves from the environment
/// (crush.charm.land/providers/custom and /configuration, read 2026-12-15). The docs name the
/// global file in two places (`~/.config/crush/crushrc` and a data-dir `crush.json`): this setup
/// writes the `crush.json` form, which Crush also reads from a project directory.
#[derive(Debug)]
pub struct CrushSetup;

impl CrushSetup {
    const KEY: &str = "llm-hub";

    fn path(lookup: impl Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
        Ok(ConfigPaths::dir(lookup, "XDG_CONFIG_HOME", ".config")?
            .join("crush")
            .join("crush.json"))
    }

    /// # Errors
    /// Returns a message when no config dir is known or the file is not valid JSON.
    pub fn plan(
        lookup: impl Fn(&str) -> Option<String>,
        endpoint: &HubEndpoint,
    ) -> Result<SetupOutcome, String> {
        let path = Self::path(lookup)?;
        let (existing, mut map) = JsonHarness::load(&path)?;
        JsonConfig::object_entry(&mut map, "providers")?.insert(
            Self::KEY.into(),
            json!({
                "name": "llm-hub",
                "type": "completions",
                "base_url": endpoint.v1_url(),
                "api_key": format!("${}", HubEndpoint::api_key_var()),
                "models": [{
                    "id": "hub/smart-auto-balance",
                    "name": "llm-hub smart auto",
                    "context_window": 128_000,
                    "default_max_tokens": 8192,
                }],
            }),
        );
        JsonHarness::outcome(&path, existing, map)
    }

    /// # Errors
    /// Returns a message when no config dir is known or the file cannot be read.
    pub fn unplan(lookup: impl Fn(&str) -> Option<String>) -> Result<SetupOutcome, String> {
        JsonHarness::removal(&Self::path(lookup)?, |map| {
            JsonConfig::object_entry(map, "providers")
                .is_ok_and(|providers| providers.remove(Self::KEY).is_some())
        })
    }

    /// # Errors
    /// Returns a message when no config dir is known or the file cannot be read.
    pub fn status(lookup: impl Fn(&str) -> Option<String>) -> Result<String, String> {
        let path = Self::path(lookup)?;
        let (_, map) = JsonHarness::load(&path)?;
        let configured = map
            .get("providers")
            .and_then(Value::as_object)
            .is_some_and(|providers| providers.contains_key(Self::KEY));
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
        move |name| (name == "XDG_CONFIG_HOME").then(|| value.clone())
    }

    #[test]
    fn the_provider_uses_an_env_reference_and_the_other_providers_stay() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("crush/crush.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            r#"{"providers":{"mine":{"type":"openai"}},"options":{"x":1}}"#,
        )
        .unwrap();

        CrushSetup::plan(home(&dir), &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();

        let json: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(json["providers"]["mine"]["type"], "openai");
        assert_eq!(json["options"]["x"], 1);
        assert_eq!(json["providers"]["llm-hub"]["type"], "completions");
        assert_eq!(json["providers"]["llm-hub"]["api_key"], "$LLM_HUB_API_KEY");
        assert_eq!(
            json["providers"]["llm-hub"]["base_url"],
            "http://hub:8410/v1"
        );
        assert!(dir.path().join("crush/crush.json.llm-hub.bak").exists());
    }

    #[test]
    fn setup_twice_is_a_no_op_and_unsetup_removes_the_provider() {
        let dir = tempfile::tempdir().unwrap();

        CrushSetup::plan(home(&dir), &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();
        let again = CrushSetup::plan(home(&dir), &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();
        assert!(again.contains("already up to date"));
        assert!(
            CrushSetup::status(home(&dir))
                .unwrap()
                .starts_with("configured")
        );

        CrushSetup::unplan(home(&dir))
            .unwrap()
            .apply(false)
            .unwrap();
        assert!(
            CrushSetup::status(home(&dir))
                .unwrap()
                .starts_with("not configured")
        );
    }
}
