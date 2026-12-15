use std::path::PathBuf;

use super::config_paths::ConfigPaths;
use super::setup_plan::{SetupOutcome, SetupPlan};
use crate::services::launch::hub_endpoint::HubEndpoint;

/// `llm-hub setup mini`: writes its own agent config `<config dir>/mini-swe-agent/llm-hub.yaml`
/// (`$XDG_CONFIG_HOME`, else `~/.config`) with `model.model_kwargs.api_base` and
/// `custom_llm_provider: openai` (SWE-agent/mini-swe-agent, `docs/models/local_models.md`, read
/// 2026-12-15). The user's own mini config is never touched. Run it with `mini -c <file>`. The key
/// comes from `OPENAI_API_KEY`; `llm-hub mini` sets it.
#[derive(Debug)]
pub struct MiniSetup;

impl MiniSetup {
    fn path(lookup: impl Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
        Ok(ConfigPaths::dir(lookup, "XDG_CONFIG_HOME", ".config")?
            .join("mini-swe-agent")
            .join("llm-hub.yaml"))
    }

    /// # Errors
    /// Returns a message when no config dir is known or the existing file cannot be read.
    pub fn plan(
        lookup: impl Fn(&str) -> Option<String>,
        endpoint: &HubEndpoint,
    ) -> Result<SetupOutcome, String> {
        let content = format!(
            "# written by `llm-hub setup mini`; run: OPENAI_API_KEY=$LLM_HUB_API_KEY mini -c this-file\nmodel:\n  model_name: \"openai/hub/smart-auto-balance\"\n  model_kwargs:\n    custom_llm_provider: \"openai\"\n    api_base: \"{}\"\n",
            endpoint.v1_url()
        );
        Ok(SetupOutcome::Write(SetupPlan {
            path: Self::path(lookup)?,
            content,
        }))
    }

    /// # Errors
    /// Returns a message when no config dir is known.
    pub fn unplan(lookup: impl Fn(&str) -> Option<String>) -> Result<SetupOutcome, String> {
        Ok(SetupOutcome::Remove(Self::path(lookup)?))
    }

    /// # Errors
    /// Returns a message when no config dir is known.
    pub fn status(lookup: impl Fn(&str) -> Option<String>) -> Result<String, String> {
        let path = Self::path(lookup)?;
        let state = if path.exists() {
            "configured"
        } else {
            "not configured"
        };
        Ok(format!("{state}: {}", path.display()))
    }

    /// Printed after the write.
    #[must_use]
    pub fn notes() -> &'static str {
        "Start it with `llm-hub mini`, or `OPENAI_API_KEY=$LLM_HUB_API_KEY mini -c <that file>`."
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

    fn xdg(dir: &tempfile::TempDir) -> impl Fn(&str) -> Option<String> + use<> {
        let value = dir.path().to_string_lossy().to_string();
        move |name| (name == "XDG_CONFIG_HOME").then(|| value.clone())
    }

    #[test]
    fn setup_writes_its_own_file_and_unsetup_removes_only_that_file() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("mini-swe-agent/mine.yaml");
        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
        std::fs::write(&other, "x: 1\n").unwrap();

        MiniSetup::plan(xdg(&dir), &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();
        let text = std::fs::read_to_string(dir.path().join("mini-swe-agent/llm-hub.yaml")).unwrap();
        assert!(text.contains("api_base: \"http://hub:8410/v1\""));
        assert!(!text.contains("api_key"));
        let again = MiniSetup::plan(xdg(&dir), &endpoint())
            .unwrap()
            .apply(false)
            .unwrap();
        assert!(again.contains("already up to date"));
        assert!(
            MiniSetup::status(xdg(&dir))
                .unwrap()
                .starts_with("configured")
        );

        MiniSetup::unplan(xdg(&dir)).unwrap().apply(false).unwrap();
        assert!(!dir.path().join("mini-swe-agent/llm-hub.yaml").exists());
        assert!(other.exists());
        assert!(
            MiniSetup::status(xdg(&dir))
                .unwrap()
                .starts_with("not configured")
        );
    }
}
